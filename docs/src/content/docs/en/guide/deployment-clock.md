---
title: "Deployment Clock"
---

Forge stores write wall-clock times to the database and compare them with times other instances wrote: token and flow expiries, cooldown availability, a mail's `next_attempt_at`, a runtime lease's `expires_at`. Every one of them comes from the instance's own [`Clock`](/crates/aster_forge_utils/#time), read after the store takes its locks, never from the database's `NOW()`. A multi-instance deployment therefore needs instance clocks that agree. These are deployment requirements; Forge's code cannot check them for you.

## Requirements

1. **Every instance runs NTP against a leap-smearing time source.**
   - AWS Time Sync Service (`169.254.169.123`, and Amazon Time Sync's public endpoints) and the GCP metadata server's NTP smear by default: the leap second is spread over about 24 hours around it, so applications never read `23:59:60` and the clock never steps back at the leap second.
   - Don't mix smeared and unsmeared sources in one group of instances; around a leap second the two groups would differ by up to one second.
   - Let chrony or ntpd step the clock only at boot (chrony's `makestep` for the startup phase) and slew it while running, so the clock doesn't jump at run time.
2. **Instance clock skew stays far below the shortest configured TTL or cooldown** (seconds to minutes). An NTP-synchronized fleet is within milliseconds, so this is easy to meet; it breaks only when NTP stops, a VM resumes from a pause, or the time source is misconfigured.
3. **Redis GCRA uses the Redis server's clock** (`TIME` inside the script), shared by every instance and unaffected by instance skew. The Redis host runs NTP too.

## What too much skew does

Stores read the clock after their locks (rule D1 of the auth redo), and fence their cleanup deletes against a re-issue or restart between select and delete (P6, P7). One case no fence can catch:

- If an instance's clock lags by more than a TTL, a row it inserts is already expired to the other instances, and their next cleanup deletes it (found in P11). This is a deployment invariant, not a store bug.

The runtime lease's safety margin must also cover clock skew between hosts; see [`aster_forge_runtime`](/crates/aster_forge_runtime/).

## A clock stepping backwards

An NTP step, a VM migration, a manual correction or an unsmeared leap second moves the wall clock backwards. Forge follows these rules (#219, after Cloudflare's 2017 leap-second outage, where the difference of two wall-clock readings came out negative and went into a function that panics on a negative argument):

- The wall clock is only for timestamps that are recorded and compared with recorded ones. Elapsed time, timeouts, intervals and backoff use a monotonic clock (`Instant`, `tokio::time`).
- Every difference between a stored timestamp and a reading may be negative, and is saturated to zero or clamped to a range: nothing panics or wraps.
- For these mechanisms a backward step only makes decisions more conservative: GCRA limits more (its `retry_after` hint stays at most one period), a mail retry is not claimed early, a processing row is not taken over early, and a verification cooldown's `retry_after` stays at most the period. They never admit anything early; they delay due work by the size of the step.

**Exception one: expiry.** Every mechanism that compares a stored (or signed) expiry with the current reading and keeps no high-water mark accepts an expired credential again after a backward step, until the clock passes its expiry once more: JWT `exp` (`JwtVerifier`), and verification links and codes, staged TOTP enrolments, and external sign-in login and pending flows that `delete_expired` has not removed yet. A step of `Δ` extends each of them by up to `Δ`.

**Exception two: the login backoff.** It counts failures per window-long epoch and reads only the current and neighbouring epochs. A step back within one window still counts in a neighbouring epoch; a step back of more than about two windows (15 minutes each by default) puts later failures in an earlier epoch, so the earlier failures no longer count and the backoff starts later.

All of these are why the clock should slew rather than step while running.

## Leap seconds

A `Clock` never returns a leap second: `SystemClock` reads Unix time, which cannot represent `:60`, and `ManualClock` and other implementations hold a reading inside one at `23:59:59.999999`. A product-supplied time inside a leap second is refused by the store with `TimestampProblem::LeapSecond`.

The CGPM resolved in 2022 to stop inserting leap seconds by 2035, and none has been inserted since 2016. Handling them is about robustness, not about a recurring event.
