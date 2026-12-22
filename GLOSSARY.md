# Glossary

Canonical domain terms for `pubg-highlight-trim`. Use these names in issues, PRs, code, and tests.

- **Source Video**: An input PUBG NVIDIA Highlight `.mp4` recording (not a replay-perspective file such as `淘汰画面` / `击倒画面`).
- **Target**: Kill-feed direction to keep — `self-death` (enemies knocking/eliminating you), `own-kill` (you knocking/eliminating others), or `both`.
- **Event Key (`event_key`)**: Normalized OCR identity of a detected knock/elimination event; paired with `target` for cross-source deduplication.
- **Candidate**: A prior event timestamp hint (from `candidate_events.csv`) used by fast scan to narrow OCR windows.
- **Brightness Gate**: Pre-OCR image filter on the kill-feed ROI during coarse scan (bypassed during refine and on match-end sources).
- **Clip**: A single trimmed segment extracted from one Source Video around a detected event.
- **Merged Output**: One or more concatenated `.mp4` videos built from published Clips via stream copy (split per Target when `--split-merge-by-target` is set).
- **Cross-Source Deduplication**: Dropping duplicate Clips across *different* Source Videos when `target + event_key` matches and aligned video frames are pixel-identical.
- **Strict Validation**: Mandatory `ffprobe` duration check on every trimmed Clip and Merged Output before atomic publication; never bypassed.
- **Native UI**: The NSH Windows desktop app (`pubg-highlight-trim-native-ui.exe`) that launches the side-by-side Rust CLI (`pubg-highlight-trim.exe`) as a separate process.

## Terms to Avoid

- **PaddleOCR / Python pipeline**: Retired; the app is Rust-only with PP-OCRv6 ONNX models.
- **Tauri / WebView2 / Vue UI**: Removed; use **Native UI**.
- **`CONTEXT.md`**: Legacy name for this file; use **`GLOSSARY.md`**.
- **Conflating `stages.trim` with `TrimSeconds`**: `stages.trim` is wall-clock phase time (encode + probe + publish); `TrimSeconds` is nested FFmpeg encode time only.
