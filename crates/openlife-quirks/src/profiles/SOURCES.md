# Built-in profile sources

Each profile matches one exact channel. [The matcher tests](../../tests/matching.rs)
reject shorter prefixes and longer lookalikes. The tests below check OpenLife
output with simulated peers. Vehicle observations are attributed to their sources.

## Honda Civic · 20772104

[HeadSwap c531d545, case h629](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/aa/AaBridge.kt#L352)
identifies this channel on a 2021 Civic. The sources below describe the
evidence for each setting separately.

### Media text and artwork

- **Title and artist, 255 bytes each.**
  [Carlife_on_box d9397d90, NativeServiceState.media](https://github.com/SadykovIV/Carlife_on_box/blob/d9397d90a1f32670f034eb07cdbe28d887a179d8/tools/boot_native/md/src/org/carlife/hulab/NativeServiceState.java#L35)
  limits both fields. Its [RH00468A notes](https://github.com/SadykovIV/Carlife_on_box/blob/d9397d90a1f32670f034eb07cdbe28d887a179d8/tools/boot_native/md/src/org/carlife/hulab/NativeServiceState.java#L157-L165)
  describe 256-byte buffers and 8-bit lengths.
  OpenLife truncates each field independently at a UTF-8 character boundary.
- **Artwork, 0 bytes.** [cp2cl f73ed161, empty cover test](https://github.com/0x5e/cp2cl/blob/f73ed1614e980ba93d44fc96ad24471cd12e0734/crates/carlife-md/src/carlife/session.rs#L4025-L4073)
  documents the wire representation for missing artwork. Field 5 is present
  with zero length. OpenLife always selects that representation for this
  profile by default. The upstream test establishes the encoding only.
  [cp2cl's encoder](https://github.com/0x5e/cp2cl/blob/f73ed1614e980ba93d44fc96ad24471cd12e0734/crates/carlife-md/src/proto.rs#L325-L336)
  requires field 5 even when the cover is missing. Carlife_on_box accepts
  covers up to 28,000 bytes. No cited source requires disabling Civic artwork.

[OpenLife media tests](../../tests/media_session.rs) check the encoded bytes.
For 86 three-byte characters and 64 four-byte emoji, fields 2 and 3 retain
85 characters (255 bytes) and 63 emoji (252 bytes). Field 5 is present and empty.

### HUD navigation

[HeadSwap c87907e6](https://github.com/YegorkaPomidorka/headswap/commit/c87907e6b6edc00a0972c5f654cb72abc8e9606c)
describes a Breeze 20832120 losing turn arrows when SHOW arrived before
the new TBT START or when voice guidance had already activated NAVI.
The author reports START arriving 14–670 ms after activation in Honda logs
and allows 1,500 ms for a fresh subscription. The observation comes from
a different Honda channel.

[HeadSwap c531d545, case h137](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/aa/AaBridge.kt#L1253-L1277)
reports missing arrows when speech kept NAVI running across a new route.
The bridge records each rise and permits one reuse before SHOW within
[5,000 ms](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/aa/AaBridge.kt#L3691).
It acquires NAVI [before TTS INIT](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/aa/AaBridge.kt#L1776-L1784)
and tracks [route and prompt ownership separately](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/aa/AaBridge.kt#L2314-L2365).
OpenLife uses these protocol observations in its Rust state machine.

[Carlife_on_box subscription handling](https://github.com/SadykovIV/Carlife_on_box/blob/d9397d90a1f32670f034eb07cdbe28d887a179d8/tools/boot_native/md/src/org/carlife/hulab/NativeServiceState.java#L29)
replays the route on START and clears its display flag on STOP.
Its [replay logic](https://github.com/SadykovIV/Carlife_on_box/blob/d9397d90a1f32670f034eb07cdbe28d887a179d8/tools/boot_native/md/src/org/carlife/hulab/NativeServiceState.java#L139-L146)
sends HIDE for an absent route only when that flag is still set.

**OpenLife behavior for 20772104**

- The route and Ch4 prompt share one writer. A prompt waits for the local
  RUNNING write before INIT. The P2L hold lasts 300 ms from the completed
  END write, in addition to MD's 700 ms silence timeout when no explicit end
  arrives. Releasing either hold alone keeps NAVI running for the other.
- A new route immediately consumes an unused rise younger than 5,000 ms.
  SHOW also consumes a rise. Otherwise a running module receives IDLE then
  RUNNING even during speech. Reuse preserves the original TBT wait.
- With an old active TBT subscription, a fresh START releases the latest
  maneuver as SHOW. At 1,499 ms it is still held. At 1,500 ms it is released
  only if the subscription remains active. STOP cancels the fallback.
- A START after route end can replay HIDE. A new route retires the ordinary
  end-of-route clear. A phone switch retains priority over maneuver updates.
  Both clear rules are OpenLife session decisions. The cited sources do not
  establish them as Civic requirements.

[State machine tests](../../tests/navigation.rs) cover delayed receipts and
clear priority. [Duplex tests](../../tests/navigation_session.rs) check module
order, the timeout boundary, SHOW and HIDE on the wire.

### Video recovery

- **2,000 ms before an opportunistic refresh.**
  [HeadSwap c531d545, ADR 0005](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/docs/adr/0005-own-idr-in-passthrough.md)
  describes Honda Vezel and Civic 11 decoders resetting after the reversing
  camera or menus without PAUSE or START. HeadSwap generates a replacement
  IDR every two seconds to reduce black-screen time. OpenLife adopts the
  interval and asks the host for a keyframe. Actual recovery depends on the
  source responding and the frame reaching the decoder.
- **1,500 ms between request attempts.**
  [Carlife_on_box d9397d90, VideoQueue](https://github.com/SadykovIV/Carlife_on_box/blob/d9397d90a1f32670f034eb07cdbe28d887a179d8/android-md/src/org/carlife/hulab/VideoQueue.java#L59-L63)
  throttles requests while waiting for an IDR after a broken frame chain.
  [VideoQueueTest](https://github.com/SadykovIV/Carlife_on_box/blob/d9397d90a1f32670f034eb07cdbe28d887a179d8/android-md/tests/org/carlife/hulab/VideoQueueTest.java#L13)
  permits a request at 0 ms, suppresses it at 10 ms and retries at 1,500 ms.

OpenLife combines these timings for this profile. An admitted phone IDR starts
the refresh clock. The first optional refresh requires an empty MD video queue.
OpenLife rechecks a busy queue after 100 ms. Explicit MD requests and outstanding
retries share one cooldown and can proceed with queued frames. The policy
leaves P-frames flowing. These are scheduling choices for the host, independent
of [cp2cl's built-in two-second throttle](https://github.com/0x5e/cp2cl/blob/f73ed1614e980ba93d44fc96ad24471cd12e0734/crates/carlife-md/src/carlife/session.rs#L168-L172).

[Video policy tests](../../tests/video.rs) cover the 1,999/2,000 ms and
1,499/1,500 ms boundaries, backlog, source replacement and delayed feedback.
They exercise the scheduler with an explicit clock, without a physical decoder.

## Mazda Connect 2 · 20622111

[HeadSwap c531d545, cases h238 and h359](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/aa/AaBridge.kt#L382)
identifies the channel. [ADR 0009](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/docs/adr/0009-usb-write-chunking-16k.md)
reports USB stalls with large video messages and budgets **12,000 bytes**
for artwork in `MEDIA_INFO`. Its separate 15,000-byte video rule is outside
this profile's scope.

[OpenLife media tests](../../tests/media_session.rs) preserve a 12,000-byte
cover and send an empty field for 12,001 bytes. The unmatched channel
`206221110` retains the same 12,001-byte cover.
