# Scheduler tuning

`[scheduler]` settings:

| Setting | Default | |
|---|---|---|
| `spin_window_us` | 20 | the timer goes off this early; the rest is a busy spin on the clock |
| `cpu` | unset | pin the scheduler thread to this CPU |
| `late_warn_threshold_us` | 1000 | a fire pass later than this logs a warning |
| `catch_up_default` | `one` | startup policy for entries without their own |
| `realtime_priority` | unset | **not applied yet**: logs a warning |

The scheduler sets its timer slack to 1 ns (`PR_SET_TIMERSLACK`).

For lower and steadier lateness on Linux:
- isolate a CPU for the scheduler: `isolcpus=domain,managed_irq,N nohz_full=N
  rcu_nocbs=N`, keep interrupts off it (`irqaffinity=`), then set `cpu = N`
- a larger `spin_window_us` hides timer wake-up jitter at the cost of CPU time
- `SCHED_FIFO` (once supported): since Linux 6.12 the fair server reserves
  time for normal tasks on each CPU, so a spinning FIFO task on a shared CPU
  is throttled; use it on an isolated CPU
- PREEMPT_RT (mainline since 6.12) bounds the worst case further

Other platforms use a plain condvar sleep (announced at startup); clock
changes are noticed only at the next wake-up.
