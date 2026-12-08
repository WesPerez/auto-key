# Screen Watch detector

Source: `screen-watch-ocr-tauri/crates/screen-watch-core`, commit
`8f0fc033801b8666c5d1914a80b92d018c365eac` (MIT, per workspace manifest).

`src/detect.rs`, `src/config.rs`, and `src/audio.rs` are copied from that
revision, including their tests. Scale search, exact indexes, lazy frame data,
and the reusable worker pool retain the upstream design. Local changes below
must be reapplied and tested when updating this vendored core.

Local adapter: `PreparedDetector::from_config_with_loader` allows AutoKey's
already decoded in-memory images to enter the same preparation path. The
original file-based `from_config` delegates to it. No temporary template files,
Tauri or OCR model is needed at runtime.

AutoKey shared `src/image_match.rs` uses the production profile defaults (threshold 0.90,
scale 1.0, two template workers), exact RGBA frame cache (one bound source,
32 MiB cap), and production scan timing (80 ms idle, 250 ms after an overrun).
Existing user interval/threshold preferences are retained.

AutoKey waits on a bounded result channel and discards late results on stop/rebind;
a global single-flight lease prevents overlapping scans. A per-scan cancellation
scope is propagated into the worker pool and checked in search loops. Allocation,
template preparation, and a single score evaluation are not interruptible.

Local extensions: `run_for_click` adds bounded-memory separate-peak validation after
the primary match. `run_at_previous` verifies a stationary target at its
last position using the same current-frame scoring; it never replays old results.
AutoKey splits partially occluded captures into visible rectangles before matching.
`run_excluding` avoids searching monitoring targets already confirmed in this frame.

The upstream sparse/coarse candidate limits can miss a high-correlation target.
`detect/bounded.rs` supplements a failed or low-confidence fast result with a
full-resolution search using Cauchy and rectangular-projection upper bounds.
Acceptance still uses normalized correlation/difference scores and the configured
threshold; this is not a score rescaling. Means, energies and dot products accumulate
in f64 to avoid large-template f32 accumulation drift. A fast score >= max(threshold,
0.95) can still return early: this is not a global-maximum guarantee. The extra
template cache stores four bytes per pixel; per-scan offsets and full integral sums
are temporary. Large absent templates can still be expensive; measure this path.

For updates, review the diff from the pinned revision and preserve the loader,
click/tracking/exclusion adapters, cancellation and bounded-search changes. Run
upstream tests plus sparse-noise/oracle/cancellation regressions and AutoKey
parity/monitor integration tests; do not overwrite these files blindly.
