# RFC: let the device worker end after a lost connection (delete `wait_for_removal`)

Status: needs a decision. No code has been changed. Line numbers refer to commit
`aa48757`.

## What exists

When a capture loses the device, `FleaWorker::run` (`src/device_worker.rs:295-307`)
does not end the worker task. It calls `wait_for_removal` (`src/device_worker.rs:433-457`),
a second `select!` loop with its own command dispatcher. Until the device is removed it:

- keeps `control_rx`, `config_change_rx`, `waveform_rx`, `notification_tx`, `batch_tx` and
  `digital_batch_tx` alive;
- drops config and waveform changes and `Pause` without a word;
- replies to every other command (`Resume`, `Calibrate0V`, `Calibrate3V`,
  `StoreCalibration`) with the notification
  `"Device disconnected. Remove it and add it again."`;
- returns on `Exit`, on a closed control or watch channel, or when a notification cannot
  be sent.

`run()` then publishes `WorkerStatus { running: false, connected: false, .. }`. It does that
on every path.

## Why it was built, and what is left of that reason

- `e4138e0` (2026-11-16) added it: "After a loss the worker must not exit:
  FleaScopeDevice stays in the UI and .expect()s on every send to the worker, so run()
  now enters wait_for_removal, which keeps the receivers alive".
- `4ac3f73` (2026-11-17) replaced those `.expect`s with logged errors. In
  `src/worker_interface.rs` today, every UI-side send handles a closed channel:
  - `signal_config_change` logs it (`:127-129`), and so do `send_control` (`:132-136`)
    and `set_waveform` (`:154-156`);
  - `start_calibrate_0v`, `start_calibrate_3v` and `start_store_calibration` return `Err`
    (`:245-263`), and `src/control_panel.rs:678-720` shows that `Err` as an error toast.
  - On the receiving side, `drain_batches` (`src/plot_area.rs:77-92`) treats `Closed` like
    `Empty`, the digital-batch loop (`src/plot_area.rs:722`) stops on any `try_recv`
    error, and the notification poll (`src/control_panel.rs:336-343`) ignores errors.

  Nothing panics if the worker drops its ends, so the original reason is gone.
- `3f3ad26` (2026-12-23, "docs: add module docs for the worker/UI channel protocol")
  then **restated** the reason in the doc comment (`src/device_worker.rs:433-436`): the
  drain exists "so a calibration requested after the disconnect gets a 'Device
  disconnected' reply instead of a bare 'channel closed' send error". The proposal says
  the doc comment still cites the `.expect`s. That is out of date. The current doc names
  the toast as the requirement. Whether that wording records a decision or only
  describes what the code does is the question below.

## Payers today (re-enumerated across the whole repository)

`rg wait_for_removal` and `rg "Device disconnected"` over the tree (source, tests, docs,
README, CI and mutants config) find only `src/device_worker.rs`:

| Where | What |
|---|---|
| `:299` | the only production call: `None => self.wait_for_removal().await` |
| `:12-13`, `:18-19` | module docs: "a closed channel in `wait_for_removal`" and "the worker then only waits to be removed" |
| `:363-366` | comment: a consumed `Exit` is fine because dropping the handle "ends `wait_for_removal`" |
| `:925-970` | test `disconnected_worker_keeps_ui_channels_open_until_exit` (calls it directly) |
| `:1235-1317` | helper `command_after_unplug_while_paused_never_reaches_port`, used by 4 tests (`:1321-1349`). It asserts that the second command after the unplug gets `Error(Device disconnected…` (`:1297-1305`) |
| `:1501-1502` | doc of `assert_scope_kept` mentions it |
| `:1515-1524` | helper `assert_scope_dropped`, used at `:1611` and `:2026`. It asserts that `Resume` gets `Error(Device disconnected…` |

Nothing is persisted or serialized, nothing calls it by name through another route, and
nothing outside the crate uses it. The worker's `JoinHandle` is dropped at spawn
(`src/device.rs:106`), so nothing waits for the task to end.

## The simpler design

After a lost connection, `run()` returns like it does on every other stop:

```rust
pub async fn run(&mut self, fleascope: IdleFleaScope) {
    tracing::info!("FleaWorker started");
    if let Some(fleascope) = self.capture_loop(fleascope).await {
        fleascope.teardown();
    }
    self.status_tx.send_replace(WorkerStatus { running: false, connected: false, update_rate: 0.0 });
    tracing::info!("FleaWorker stopped");
}
```

The worker's channel ends drop with it. The UI already handles each closed channel, as
listed above.

### What would be deleted (production code only)

- `wait_for_removal`: 21 code lines (`:437-457`) plus its trailing blank line. That is a
  second `select!` loop and a second command dispatcher.
- `run()`: the two-arm `match` becomes one `if let` (about 1 line less).
- Estimate: about **−23 production lines, +0**. One state goes away ("disconnected but
  still serving"), and so does the second place that decides what a command means.
- Comments and docs would also change. The 4-line doc comment goes. Module docs
  `:12-13`/`:18-19` and the comment at `:363-366` would be rewritten to say the worker
  ends after a lost connection. These lines are not counted above.

### Tests that would change (not counted above)

- Delete `disconnected_worker_keeps_ui_channels_open_until_exit`. It only checks the
  removed behavior.
- `command_after_unplug_while_paused_never_reaches_port`: keep the "no byte reaches the
  port", lost-status and first-notification checks. Replace the second-command check
  with "the next `notification_rx.recv()` returns `None`" (the worker is gone), or
  "`control_tx.try_send` returns `Closed`". The `Exit` send goes. Today the `try_send` is
  `.unwrap()`ed, so it would panic.
- `assert_scope_dropped`: replace its assertion the same way. "The worker closed its
  channels" checks "scope dropped" more directly than a toast does.

These are changed **assertions**, not changed call shapes. That is why this is an RFC
and not a direct change.

## What changes for users (who sees what)

All of these concern a device that has already lost its connection. By then its LED is
red and the toast "Lost connection to the device." has already been queued.
`tokio::sync::mpsc` delivers buffered messages before `None`, so that toast still shows
after the worker drops `notification_tx`.

| Action on a disconnected device | Today | After |
|---|---|---|
| Click RUN | toast "Device disconnected. Remove it and add it again." | no toast; ERROR log "Failed to send control command: channel closed" |
| Click 0V / 3V / STORE | info toast "0V cal started - <name>", then error toast "Device disconnected. Remove it and add it again." | one error toast, e.g. "0V cal failed - <name>: Failed to send calibration command: channel closed" |
| Change probe, time frame, trigger, mode or digital settings | silently dropped by the worker | ERROR log "Failed to send config change signal: …" on each change |
| Change the waveform | silently dropped | ERROR log "Failed to send waveform configuration: …" |
| Remove the device | `Exit` delivered, worker ends | `Exit` cannot be sent: one ERROR log "Failed to send control command: channel closed" per removal |

The proposal did not count the last three rows, which are ERROR-level logs. They are not
crashes, but they would show up in a log on normal use.

## Shapes considered

1. **Delete `wait_for_removal`** (above). Smallest code. The user-facing changes are the
   ones in the table.
2. **Keep it as is.** Choose this if the hint "Remove it and add it again" is wanted.
   Nothing more needs doing: the doc comment already gives the real reason.
3. Move the hint to the UI: the control panel checks `device.status().connected` before
   sending. This adds UI code in place of the worker code it removes, and does not make
   the code smaller. It is listed only to rule it out under the shrink rule.

## The question for a human

> Is the reply **"Device disconnected. Remove it and add it again."** to RUN and
> calibration clicks on a disconnected device still a requirement? The `3f3ad26` doc
> comment names it as one.
>
> - **No:** take shape 1. The changes in the table are accepted: no toast on RUN, a
>   "…cal failed…: channel closed" toast on calibration, and ERROR logs for edits and
>   removal of a dead device. The three tests above get rewritten.
> - **Yes:** take shape 2 and close this RFC. Then record the decision (for example in
>   the `wait_for_removal` doc comment) so later scans do not raise it again.
