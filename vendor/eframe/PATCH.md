# Local eframe 0.29.1 patch

Source: crates.io `eframe` 0.29.1, with its original source metadata in
`.cargo_vcs_info.json`. Licenses are copied from the upstream 0.29.1 tag.

`src/native/run.rs::check_redraw_requests` differs from upstream code.
It starts from `ControlFlow::Wait` and drops redraw requests for invisible
windows before selecting `Poll`. On Windows an invisible window does not
deliver the requested `WM_PAINT`; the original loop leaves `Poll` active with
an empty repaint map, consuming a CPU core indefinitely.

Normal visible redraw deadlines and native events still wake the loop.
AutoKey's tray activation already restores the native window before asking
egui to render. Profile switching and tray status do not depend on rendering.

Validation: `scripts/packaged-startup-smoke.ps1` checks hidden hotkeys,
held-key repeat suppression, rapid presses, native activation, close-to-tray,
and idle CPU after at least one delayed redraw deadline has elapsed.

Remove this override when upgrading to an eframe version with an equivalent
fix, after rerunning that smoke test.

`src/native/epi_integration.rs::EpiIntegration::new` also respects an explicitly
hidden initial viewport instead of unconditionally showing it after its first
paint. Normal startup leaves `visible` unspecified and retains the original
behavior. This permits `build.bat -BackgroundOnly` to verify the application
without showing or activating its window.
