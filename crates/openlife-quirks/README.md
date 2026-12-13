# openlife-quirks

Optional head-unit profiles for OpenLife MD. Profiles hold static media, navigation
and video recovery settings. Each connection owns its runtime state.

See [profile sources and regression cases](src/profiles/SOURCES.md) for the
evidence behind each built-in channel and setting.

## Profile API in 0.1.0

`Profile` gained an optional `navigation` field and is now `#[non_exhaustive]`.
Replace external struct literals with `Profile::new(id, name)` and the
`with_rules`, `with_policy` and `with_navigation` builders. A new profile is
manual-only, with no overrides. Existing JSON without `navigation` still
round-trips without that field.

```rust
use openlife_quirks::{Matcher, Profile, Rule, policies::navigation::NavigationPolicy};

let mut matcher = Matcher::default();
matcher.register(Profile::new("demo", "Demo")
    .with_rules(vec![Rule::Exact("demo-channel".into())])).unwrap();

let policy = matcher.matched(Some("20772104"))
    .and_then(|profile| profile.navigation)
    .map(NavigationPolicy::new);
```

Only `honda-20772104` enables navigation retriggering and a 1,500 ms wait
for a fresh START while the old subscription remains active. For Mazda and
unmatched channels the driver forwards ordinary route and turn commands
without retriggering, delaying, or synthesizing a SHOW for a standalone UPDATE.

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
- The timer starts when the driver processes the successful Running receipt.
  It uses the same Tokio clock for events and deadlines. The receipt carries
  a subscription sequence, so delayed consumption does not change which START
  qualifies. Scheduling latency can extend the wire-to-wire interval.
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
  command, use the host's commit time. The MD receipt identifies the subscription
  at acceptance but carries no timestamp. Delaying feedback without recording
  that time can delay the timeout.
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
