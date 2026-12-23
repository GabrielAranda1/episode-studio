# Episode Studio

A local desktop app (Rust + egui) for publishing no-commentary gameplay episodes.
It picks a good thumbnail frame from a long recording and "sanitizes" it
(levels, contrast, saturation, sharpening). YouTube metadata automation comes next.

## How it works

1. Pick a recording from a folder (typically a network share with raw OBS captures).
2. **Analyze** samples one frame every N seconds with ffmpeg. It seeks on the input side
   and uses VideoToolbox hardware decode, so a 12 GB / 1 h recording over the LAN only takes
   about 50 seconds and the whole file is never read.
3. Each frame is scored on sharpness, colorfulness and contrast, with penalties for:
   - near-black frames (fades, loading screens)
   - menus and inventories (many long axis-aligned edges)
   - subtitles (outlined glyphs lined up in the lower screen)
4. The top candidates are picked with a minimum time gap plus perceptual-hash and
   color-histogram de-duplication, then re-extracted at full resolution.
5. The #1 candidate becomes the thumbnail automatically. Click any other candidate
   (or grab a specific timestamp) to replace it, and tune the sanitize sliders live.

Output goes to `~/Movies/episode-studio/<video name>/` (configurable):
`thumbnail.jpg` (1280x720), the candidate frames, and `analysis.json`.

## Requirements

- macOS (VideoToolbox decode, Finder reveal, `smb://` mounting)
- `ffmpeg` and `ffprobe` (`brew install ffmpeg`)
- Rust toolchain (`brew install rustup && rustup default stable`)

## Run

```sh
cargo run --release
```

Or build a double-clickable app bundle:

```sh
scripts/bundle.sh            # target/Episode Studio.app
scripts/bundle.sh --install  # also copies it to ~/Applications
```

Headless helpers, useful when tuning the scoring:

```sh
cargo run --release -- analyze "/path/to/recording.mkv"
cargo run --release -- score frame1.png frame2.png
```

## Keyboard

- Left / Right arrows: move the selection through the candidates
