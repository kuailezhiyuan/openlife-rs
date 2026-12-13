# openlife-quirks

Optional head-unit profiles for OpenLife MD. Profiles hold static media, navigation
and video recovery settings. Each connection owns its runtime state.

See [profile sources and regression cases](src/profiles/SOURCES.md) for the
evidence behind each built-in channel and setting.

## Profile API in 0.1.0

`Profile` is `#[non_exhaustive]`. Start with `Profile::new(id, name)` and add
rules and settings with the builders. The optional `navigation` field controls
HUD behavior. `navi_module` enables sharing with Ch4 prompts. Existing JSON
without either setting round-trips without adding it.

```rust
use openlife_quirks::{Matcher, Profile, Rule, policies::navigation::NavigationPolicy};

let mut matcher = Matcher::default();
matcher.register(Profile::new("demo", "Demo")
    .with_rules(vec![Rule::Exact("demo-channel".into())])).unwrap();

let policy = matcher.matched(Some("20772104"))
    .map(NavigationPolicy::from_profile);
```

Only `honda-20772104` enables navigation retriggering and a 1,500 ms wait
for a fresh START while the old subscription remains active. For Mazda and
unmatched channels the driver forwards ordinary route and turn commands
without retriggering or synthesizing a SHOW for a standalone UPDATE.
Ch4 playback on these channels leaves NAVI alone.

On Honda, the route and the prompt each hold NAVI. The driver waits for
Running to finish writing before releasing the first PCM for INIT. An explicit
end, format change or 700 ms of silence closes the player. After END finishes
writing, the prompt keeps its hold for `tts_hangover_ms` (300 ms). A new
prompt cancels that release. The last holder to leave returns NAVI to Idle.

A new route can reuse a Running transition once, before SHOW and strictly
within `fresh_rearm_window_ms` (5,000 ms). Reuse consumes the transition
immediately and keeps the original START sequence and deadline. An older or
already consumed transition requires Idle followed by Running even during
speech. Set the window to zero to force this sequence whenever NAVI is running.

## Tokio driver

Enable `Subscriptions.navigation` before the handshake. In each
`Delegate::navigation(control)` callback, replace the previous handle and
start a separate task using a snapshot of the matcher.

```rust
let (nav, driver) = NavigationDriver::new(control, matcher.clone());
let task = tokio::spawn(driver.run());
```

- Forward `Delegate::event` to `nav.on_event(&event)` and `Delegate::channel_id`
  to `nav.channel_id(channel)`. Handle send errors in the callback and observe
  the task result outside the MD loop. Never wait for the task in a callback.
- Forward `Delegate::tts(event)` to `nav.on_tts(event)` and return its result.
  Without this callback MD plays prompts directly. Keep this driver as the
  sole writer of NAVI. `NavigationInput::ModuleChanged` reports an observation.
  It does not acquire a hold or establish a fresh transition.
- Use `matcher.set_manual(Some("honda-20772104"))` before creating the driver
  to pin a profile. Otherwise the connection starts in direct mode and later
  channel reports update the policy in place. Actions already sent are final.
- Send host events with `nav.send(NavigationInput::RouteStarted(id))` and
  `nav.send(NavigationInput::TurnChanged(id, turn))`. Use one navigation
  producer instead of mixing the driver with the legacy outlet.
- The mailbox is unbounded so synchronous callbacks never wait for space.
  Feed navigation events only. The driver waits for `NavigationControl::reserve()`
  while coalescing updates. It processes up to 16 queued inputs per batch
  before advancing the timer or submitting the latest command through the
  permit. Only one command can be awaiting a receipt at a time.
- The driver requires confirmed module writes even before the channel is known.
  A late Honda match can make Ch4 depend on a previous route command. TCP and
  USB support these writes. The receipt records the subscription sequence at
  admission and the time of local completion. A START between those events counts.
  Completion gives no information about playback on the head unit.
- MD disconnect or dropping all handle clones stops the driver. Commands
  already accepted into the MD queue cannot be recalled.

See [the duplex host](tests/navigation_session.rs) for complete callback wiring.

## Driving the state machine

- Construct one controller per connection. Supply any existing module state
  and TBT subscription before starting a route. Use a distinct `RouteId` for
  each route, including across phone changes. A hidden maneuver does not end a route.
- Pass a monotonic `Duration` to `handle`. Forward effective MD notifications
  via `Event::from_md`. Raw subscription messages, including media, are excluded.
- Execute at most one returned command at a time. Feed the result back exactly
  once. Continue forwarding incoming events while waiting. For an applied
  module command, use the timestamp from `NavigationPermit::send_module_confirmed`.
- With sharing enabled, deliver `Event::TtsStarting` on the first PCM and
  release INIT when `tts_ready()` is true. Deliver `Event::TtsEndWritten` at
  the END completion time. Keep processing route and subscription events throughout.
- After `QueueFull` or `NotReady`, send `Ready` when submission can resume.
  Only `Tick` releases an expired wait. Schedule it at the absolute `next_deadline()` and reschedule after each event.
- With the Honda profile, a new TBT START after route end replays HIDE.
  Starting another route discards that replay. A phone change requires a
  separate clear that takes priority over ordinary maneuver updates.
- On phone replacement send `SourceChanged` and retain the HU subscription.
  On disconnect discard the controller or send `Disconnected` and discard all
  old connection events and receipts. No timers or transport tasks run here.

## Video recovery policy

Only the built-in Honda 20772104 profile supplies `video_recovery`. The field
is optional and omitted from JSON when absent. Selecting a profile alone
leaves MD's built-in keyframe handling unchanged. There is no background task.

```rust
use openlife_quirks::{Matcher, policies::video::VideoRecoveryPolicy};

let matcher = Matcher::default();
let policy = matcher.matched(Some("20772104"))
    .and_then(|profile| profile.video_recovery)
    .map(VideoRecoveryPolicy::new);
```

- Pass MD events in order with `Event::Md`. Assign a fresh `SourceId` to each
  validated phone stream. Retire it with `SourceUnavailable` on source loss.
- Call `handle(now, event)` with monotonic durations from one origin. Report
  `PhoneIdrAccepted` only for a phone IDR admitted while encoding is enabled.
  Exclude UI frames and rejected submissions.
- Dispatch each `RequestKeyframe` immediately. Report `RequestFinished(id)`
  once even on cancellation or failure, logging errors in the host. The
  receipt frees the slot. Only an admitted IDR satisfies a live request.
- Reschedule `next_deadline()` after each event. At the deadline deliver
  `Tick { queue_empty }` with a fresh MD queue snapshot. Process already
  available IDR and source changes before advancing the timer.
- Discard the policy and pending events on disconnect. The host owns I/O,
  including cancellation of any outstanding request when its source retires.
