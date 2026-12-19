<p align="center"><img src="assets/icon-macos.png" width="128" alt="Wring icon"></p>

<h1 align="center">Wring</h1>

<p align="center">Shrink the videos on your Android phone and put them back.<br><a href="https://github.com/madhavbiju/wring">github.com/madhavbiju/wring</a></p>

Wring is a desktop app for macOS, Windows and Linux. It pulls videos off an Android phone over USB, re-encodes them to HEVC on your GPU, and (if you want) swaps the originals on the phone for the smaller copies. Recording date, GPS location, orientation and device tags are kept, so the gallery still shows them in the right place.

## How it works

1. **Find**: scans the folders you pick, or searches the whole phone for folders with videos.
2. **Pull**: copies each video to your computer over adb.
3. **Compress**: HEVC 10-bit with the best encoder your machine has (VideoToolbox, NVENC, Quick Sync, AMF, or x265 on the CPU), downscaled to 1080p by default.
4. **Verify**: checks the output's duration and streams against the original, and keeps the original if compressing didn't make it at least 5% smaller.
5. **Replace** (optional): uploads under a temporary name, checks the size, restores the file date, then swaps it in and asks the gallery to rescan.

Pulling, compressing and uploading run at the same time, so USB and GPU work overlap. Slow-motion videos are skipped so Samsung's speed edits survive. Originals stay on your computer unless you turn that off.

## Using it

1. Turn on **USB debugging** on the phone (Settings → Developer options) and plug it in.
2. Allow the prompt on the phone.
3. Pick folders, press **Scan selected folders**, choose videos, press **Compress**.

Leave **Replace videos on phone** off the first time and check the results with **Open output folder**. You can push them to the phone afterwards with **Replace on phone**.

## Building

Needs Rust, plus `ffmpeg`, `ffprobe` and `adb` on your `PATH` for development:

```bash
brew install ffmpeg && brew install --cask android-platform-tools   # macOS
cargo run
cargo test
```

To package with the tools bundled:

```bash
scripts/fetch-binaries.sh          # or scripts/fetch-binaries.ps1 on Windows
cargo install cargo-packager
cargo packager --release
```

Built with [GPUI](https://github.com/zed-industries/gpui) and [GPUI Kit](https://github.com/longbridge/gpui-kit). Video processing by [FFmpeg](https://ffmpeg.org), run as a separate program under its own license.

## Author

[Madhav Biju](https://github.com/madhavbiju)
