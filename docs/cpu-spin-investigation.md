# Daemon CPU Spin — Investigation & Fix

Commit: `0c8bdc7` — *fix(daemon): cap D-Bus monitor loops at 10 Hz to stop CPU spin*

## Symptom

`razer-daemon` pinned one CPU core at ~99% continuously. Recurring, not a
one-off. The daemon was otherwise functional (keyboard control, screensaver
dimming all worked) — it just burned a core in the background.

## Where it came from

The daemon runs four threads:

| TID (sample run) | Role | Source |
|---|---|---|
| 4092 | main socket loop | `comms::create()` accept loop |
| 4101 | **screensaver monitor** | `start_screensaver_monitor_task()` |
| 4102 | battery / AC monitor | `start_battery_monitor_task()` |
| 4103 | shutdown signal handler | `start_shutdown_task()` |

Thread **4101 (screensaver monitor)** was the offender — 99.7–99.9% CPU,
~33 min of accumulated CPU time since daemon start.

## How it was traced

Per-thread profiling via `/proc/<tid>/`, since we couldn't `ptrace`/`strace`
the thread without root:

- `/proc/4101/stat` → state `R` (running), `wchan = 0` (in user space, not
  blocked on a syscall).
- Context switches: thousands of **non-voluntary** vs a handful of voluntary
  → the scheduler was preempting a busy thread, not waking a sleeping one.
- **User vs kernel time: 155,053 vs 41 jiffies → 99.97% user space.**
  This is the decisive clue. A thread genuinely reading hundreds of messages
  per second off a socket would spend heavy time *in the kernel*
  (`read`/`recvmsg`/`poll`). 99.97% user space means it was **spinning in
  user space**, not doing real high-rate I/O.

## Root cause

The monitor loop trusted `Connection::process(timeout)` to block for its full
1-second timeout when idle:

```rust
loop {
    dbus_session.process(Duration::from_millis(1000)); // assumed to block ~1s
    // ...handle result...
}
```

It doesn't, reliably. In `dbus-rs` 0.9.7, `process()` calls
`blocking_pop_message(timeout)`, which **short-circuits**:

```rust
pub fn blocking_pop_message(&self, timeout) -> Result<Option<Message>> {
    if let Some(msg) = self.pop_message() { return Ok(Some(msg)) } // ← no blocking
    self.read_write(Some(timeout))?;                               // only reached if queue empty
    Ok(self.pop_message())
}
```

If there is anything in libdbus's internal queue, `process()` returns
**immediately** instead of honoring the 1s timeout. The loop body does almost
no work, so it just spins — calling `process()` hundreds of times per second.

Also note: **`process()` dispatches exactly one message per call** (it pops a
single `Option<Message>`, dispatches it, returns). This matters for the fix
(below).

### Two hypotheses for *why* the queue kept returning messages

1. **Spurious wakeups** — `process()` returning fast on an essentially empty
   queue (e.g. `read_write` returning on a writable socket without a real
   inbound message).
2. **Wrong-bus flood** — `new_session()` landing on the system bus and
   catching NetworkManager's access-point-scan signal bursts.

The verification (below) confirmed **#1**: RSS stayed flat (no real backlog)
and screensaver dimming still worked (so the connection *is* on the right bus
and receiving Mutter/ScreenSaver signals). The 99.97%-user-space measurement
already pointed here — a real flood would have shown kernel time.

## The fix

Enforce a **minimum 100 ms per loop iteration** (cap at ~10 Hz) on both the
screensaver and battery monitor loops:

```rust
loop {
    let loop_start = std::time::Instant::now();
    match dbus_session.process(time::Duration::from_millis(1000)) {
        Ok(true)  => { /* handle dispatched message */ }
        Ok(false) => { /* idle */ }
        Err(e)    => { eprintln!("...{e}"); thread::sleep(Duration::from_secs(1)); }
    }
    // process() can return instantly when messages are queued, bypassing its
    // timeout — cap at 10 Hz to prevent CPU spin.
    let elapsed = loop_start.elapsed();
    if elapsed < time::Duration::from_millis(100) {
        thread::sleep(time::Duration::from_millis(100) - elapsed);
    }
}
```

Why this is safe and low-impact:

- **Healthy case:** when `process()` genuinely blocks ~1s, `elapsed > 100ms`,
  so no extra sleep is added — zero added latency for real events.
- **Spin case:** `elapsed ≈ 0`, so it sleeps ~100ms. Real screensaver/battery
  events are a handful per *minute*, so up to 100ms of added latency is
  imperceptible, and no messages are dropped.

Two cleanups went in the same commit:

- **De-shadowed the `match_signal` tokens.** Each `let _id = …` rebind dropped
  the previous token. The tokens only matter for *removal* and live for the
  thread's lifetime, so behavior was unchanged — but it was a latent trap.
  Renamed to `_token_display` / `_token_idle` / `_token_screensaver` and
  `_token_ac` / `_token_battery` / `_token_login`.
- Removed the diagnostic instrumentation added during the investigation.

## Verification (on hardware)

| Check | Result |
|---|---|
| CPU on monitor threads | ~0% ✅ |
| `VmRSS` over time | flat at 5600 kB across samples ✅ |
| Screensaver keyboard dimming | still works ✅ |

The flat RSS is the important one: it proves the queue is **not** growing,
i.e. the spin was spurious wakeups rather than a genuine message flood. (See
the "drain loop" note below for why that distinction matters.)

## What to watch while monitoring this fix

```bash
# CPU + memory of the daemon
top -p "$(pgrep -x razer-daemon)"

# RSS trend — should stay flat
while sleep 30; do grep VmRSS /proc/"$(pgrep -x razer-daemon)"/status; done
```

- **CPU should sit near 0** at idle.
- **RSS should stay flat.** If it climbs steadily over time, that means
  messages *are* genuinely arriving faster than 10/sec and the cap is letting
  the queue grow — see the hardening note.
- **Screensaver dimming** should continue to work (blank the screen, keyboard
  light turns off).

## Optional hardening (not applied — only if RSS ever climbs)

Because `process()` handles **one message per call**, the 10 Hz cap means the
daemon drains at most ~10 messages/sec. If a real flood ever arrived faster
than that, the internal queue would grow unbounded (rising RSS + latency).

The guard against that is to **drain the queue each wake before sleeping**:

```rust
loop {
    let loop_start = std::time::Instant::now();
    dbus.process(Duration::from_millis(1000));         // block for the first msg
    let mut drained = 0;
    while drained < 64 && dbus.process(Duration::from_millis(0)) == Ok(true) {
        drained += 1;                                  // non-blocking drain, bounded
    }
    let elapsed = loop_start.elapsed();
    if elapsed < Duration::from_millis(100) {
        thread::sleep(Duration::from_millis(100) - elapsed);
    }
}
```

The bound (`< 64`) matters: if `process(0)` *also* short-circuits and keeps
returning `Ok(true)`, an unbounded drain would reintroduce the original spin.

**Not applied** because the flat-RSS verification proved there is no flood —
real event rates here are a few per minute, so the simple floor is sufficient.
Revisit only if the daemon's memory is observed climbing over time.
