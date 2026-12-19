#!/usr/bin/env bash
# Downloads adb + ffmpeg/ffprobe into resources/ for bundling (macOS / Linux).
set -euo pipefail
cd "$(dirname "$0")/.."
out=resources; mkdir -p "$out"; tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
case "$(uname -s)" in
  Darwin) pt=darwin
          arch=$([ "$(uname -m)" = arm64 ] && echo arm64 || echo amd64)
          for b in ffmpeg ffprobe; do
            curl -fL "https://ffmpeg.martin-riedl.de/redirect/latest/macos/$arch/release/$b.zip" -o "$tmp/$b.zip"
            unzip -o -q "$tmp/$b.zip" -d "$out"
          done ;;
  Linux)  pt=linux
          curl -fL https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linux64-gpl.tar.xz -o "$tmp/ff.tar.xz"
          tar -xJf "$tmp/ff.tar.xz" -C "$tmp"
          cp "$tmp"/ffmpeg-*/bin/{ffmpeg,ffprobe} "$out/" ;;
esac
curl -fL "https://dl.google.com/android/repository/platform-tools-latest-$pt.zip" -o "$tmp/pt.zip"
unzip -o -q "$tmp/pt.zip" -d "$tmp" && cp "$tmp/platform-tools/adb" "$out/"
chmod +x "$out"/*
ls -la "$out"
