# Estrimer Mini

A tiny camera, photo and screen recorder for Wayland, in a black-and-white
Macintosh Retro look that follows the system light/dark setting.

<p align="center">
  <img src="screenshots/light.png" width="49%" alt="Estrimer Mini in light mode: camera preview, mode buttons, record button and filmstrip">
  <img src="screenshots/dark.png" width="49%" alt="The same window in dark mode">
</p>

- **Vídeo**: camera + microphone, AV1 encoded on the GPU (VA-API) with Opus, in MP4.
  The mic goes through WebRTC voice processing (noise suppression, high-pass,
  automatic gain with a limiter).
- **Foto**: a PNG of the preview.
- **Pantalla**: the window hides and the screen is recorded with `wf-recorder`
  (AV1 on the GPU, VP8/WebM fallback). Launch `estrimer-mini` again to stop.
- **Flotante**: the camera floats above every window (a layer-shell overlay),
  so it shows up in screen recordings, for screencasts and streaming. Drag it
  to move it, scroll or double-click to resize. The button cycles
  on → zoom ×2 (centre of the shot) → off.

  <img src="screenshots/floating.png" width="320" alt="The floating camera: a framed picture with a hard shadow">
- **Ajustes**: brightness, contrast, gamma, saturation and exposure, set on the camera
  itself (V4L2), so they cost nothing per frame and are remembered.
- Camera and microphone pickers (infrared sensors hidden), 720p/1080p, mirror,
  3 s countdown, mic level meter, and a filmstrip to play, reveal or trash
  recordings.

Recordings go to `~/Videos/Estrimer Mini` (your XDG videos folder). The interface
is in Spanish.

## Why it is light

It is a single ~650 KB Rust binary (GTK4 + GStreamer). The camera preview never
leaves the GPU: VA-API decodes the camera's MJPEG, scales and mirrors it, and
hands GTK a DMABuf. On an Intel Core Ultra 200V it uses about 12 % of one core
while previewing and ~125 MB of memory; `wf-recorder` uses about 8 % while
recording the screen.

Fedora's Intel media driver ships without H.264 encoding, so video is AV1,
which the GPU encodes. Without a VA-API AV1 encoder it falls back to
`openh264enc` (software).

## Keys

| Key | Action |
|---|---|
| Space | Record / stop / take photo (play/pause while viewing) |
| Esc | Back to the camera |
| F | Next mode (Vídeo → Foto → Pantalla) |
| P | Screen mode |
| C | Floating camera (on → ×2 → off) |
| A | Camera settings |
| E | Mirror |
| T | 3 s countdown |
| M | Microphone |

## Requirements

A Wayland compositor with `wlr-layer-shell` and `wlr-screencopy` (tested on
niri; the focused output is read from `niri msg`, other compositors record the
only output or ask `wf-recorder` which one). On Fedora:

```bash
sudo dnf install gtk4-devel gtk4-layer-shell-devel gstreamer1-devel \
  gstreamer1-plugins-base-devel gstreamer1-plugins-good gstreamer1-plugins-bad-free \
  gstreamer1-plugin-gtk4 libva-intel-media-driver wf-recorder cargo
```

## Install

```bash
./install.sh
```

Builds a release binary and installs it to `~/.local/bin`, with a desktop entry
and icon. A compositor key binding that runs `estrimer-mini` both opens the window
and stops a screen recording.

## Test camera

`ESTRIMER_TEST_CAMERA=1 estrimer-mini` replaces the webcam with colour bars (the
screenshots above were taken that way).

## License

MIT
