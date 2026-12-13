# openlife-quirks

Optional head-unit profiles for OpenLife MD. Static media overrides and
navigation settings live in the profile. Each connection owns its own HUD state.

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
unmatched channels, keep using the host's normal navigation path.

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
  Schedule `Tick` at the absolute `next_deadline()` and reschedule after each event.
- On phone replacement send `SourceChanged` and retain the HU subscription.
  On disconnect discard the controller or send `Disconnected` and discard all
  old connection events and receipts. No timers or transport tasks run here.
