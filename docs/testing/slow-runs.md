# Diagnosing a run that got slow

A title can go from a steady frame rate to three or four times slower partway through, with the
same build and the same settings. Two host conditions cause that on Apple Silicon, and neither is
visible from inside the guest process. This note says how to tell them apart and what each one
means.

`bx-cli doctor` prints the two host values and the exact log predicates below, without changing
either setting.

## 1. The GPU driver evicting wired memory

macOS wires the memory a GPU submission needs. When the memory a submission still needs wired is
more than the room left under the system-wide limit, the driver first tries to evict other GPU
memory. If it runs out of memory it may evict, its kernel log records `FAILED To Free`, and the
submission waits inside macOS's GPU submit call while the driver frees and re-wires memory. The GPU
itself is mostly idle during that wait; the frame time goes to the driver.

How to check after a slow run:

```sh
/usr/bin/log show --last 30m --predicate 'process == "kernel" AND eventMessage CONTAINS "FAILED To Free"' | grep -c "FAILED To Free"
```

A non-zero count means this cause. The relevant setting is the system-wide wired-memory limit,
`vm.global_user_wire_limit`, which `doctor` prints. It is **not** the amount of memory the title or
the GPU uses; raising it changes how much programs may lock in RAM, nothing else.

**BetterXen does not change it.** Raising a system-wide limit needs `sudo` and affects every
application on the machine, so `bx-cli` only reports the value. If you raise it yourself, note the
current value first so you can put it back; it lasts until the next restart.

## 2. App Nap

When a game window is covered or not visible, macOS can put the process at low priority (App Nap).
Frame times then stretch with the GPU mostly idle, and the same run gets fast again when the window
is brought forward.

How to check after a slow run:

```sh
/usr/bin/log show --last 30m --predicate 'process == "runningboardd" AND eventMessage CONTAINS "Set AppNap state"' | grep -c "cpu:Y"
```

A non-zero count means this cause. `defaults read -g NSAppSleepDisabled` (printed by `doctor`) shows
whether App Nap is already disabled system-wide; unset means it is on.

**BetterXen does not change it.** The `NSAppSleepDisabled` default applies to every application, not
only the ones this project runs, so disabling it is a user decision, not a launcher default. A
per-process fix inside the Wine runtime would be the right long-term answer and is not implemented.

## What this does not explain

Both causes produce a slowdown with the GPU mostly idle. A slowdown with the GPU busy is a
different problem: check `bx-cli trace` for a growing count of unimplemented APIs or COM vtable
slots, and check the conformance receipts (`scripts/hybrid/accept-m3.sh`, `accept-m4.sh`,
`accept-m5.sh`) before blaming the host.

## Provenance

Both causes are documented from an independent, measured console-on-Apple-Silicon stack; see
[the adaptation audit](../research/victory-halfwave-adaptation-audit.md) item 2 for the source and
the measured rates. BetterXen has **not** reproduced those experiments on its own synthetic
workloads, so treat the causes as a documented hypothesis to check against a slow run here, not as
a measured property of this stack.
