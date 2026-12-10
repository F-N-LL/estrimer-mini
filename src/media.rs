//! GStreamer pipelines (camera, player, thumbnails) and the wf-recorder screen recorder.
use gst::glib;
use gst::prelude::*;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub fn has(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

/* ---------- devices ---------- */

pub struct Camera {
    pub label: String,
    pub path: String,
    pub caps: gst::Caps,
}

pub struct Mic {
    pub label: String,
    /// PulseAudio/PipeWire source name, as pulsesrc and wf-recorder take it.
    pub name: String,
}

fn provider_devices(provider: &str) -> Vec<gst::Device> {
    let Some(p) = gst::DeviceProviderFactory::by_name(provider) else { return vec![] };
    // Asking for devices without start() probes once, which is all we need.
    p.devices().into_iter().collect()
}

/// Path of the stand-in camera (ESTRIMER_TEST_CAMERA=1): colour bars, no webcam needed.
const TEST_CAMERA: &str = "test";

pub fn cameras() -> Vec<Camera> {
    if std::env::var_os("ESTRIMER_TEST_CAMERA").is_some() {
        return vec![Camera { label: "Test pattern".into(), path: TEST_CAMERA.into(), caps: gst::Caps::new_any() }];
    }
    provider_devices("v4l2deviceprovider")
        .into_iter()
        .filter(|d| d.has_classes("Video/Source"))
        .filter_map(|d| {
            let caps = d.caps()?;
            // Skip infrared sensors: they only offer grey frames (GRAY8, or DMA_DRM "R8").
            let colour = caps.iter().any(|s| {
                s.name() == "image/jpeg"
                    || s.get::<&str>("format").map(|f| !f.starts_with("GRAY") && f != "DMA_DRM").unwrap_or(false)
            });
            let path = d.properties()?.get::<String>("device.path").ok()?;
            colour.then(|| Camera { label: d.display_name().to_string(), path, caps })
        })
        .collect()
}

pub fn mics() -> Vec<Mic> {
    provider_devices("pulsedeviceprovider")
        .into_iter()
        .filter(|d| d.has_classes("Audio/Source"))
        .filter(|d| {
            d.properties()
                .and_then(|p| p.get::<String>("device.class").ok())
                .map(|c| c != "monitor")
                .unwrap_or(true)
        })
        .filter_map(|d| {
            let name = d.property::<Option<String>>("internal-name")?;
            Some(Mic { label: d.display_name().to_string(), name })
        })
        .collect()
}

pub fn default_mic() -> Option<String> {
    let out = Command::new("pactl").arg("get-default-source").output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Best capture mode for a target height: MJPEG at 30 fps if possible, else raw.
fn pick_caps(caps: &gst::Caps, height: i32) -> (String, bool) {
    let mut best: Option<(i32, i32, bool)> = None; // (w, h, jpeg)
    for s in caps.iter() {
        let jpeg = s.name() == "image/jpeg";
        if !jpeg && s.name() != "video/x-raw" {
            continue;
        }
        let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height")) else { continue };
        if h > height {
            continue;
        }
        let better = match best {
            None => true,
            Some((_, bh, bj)) => h > bh || (h == bh && jpeg && !bj),
        };
        if better {
            best = Some((w, h, jpeg));
        }
    }
    match best {
        Some((w, h, true)) => (format!("image/jpeg,width={w},height={h},framerate=30/1"), true),
        Some((w, h, false)) => (format!("video/x-raw,width={w},height={h}"), false),
        None => ("video/x-raw".into(), false),
    }
}

/* ---------- camera pipeline ---------- */

pub struct CamConfig<'a> {
    pub camera: &'a Camera,
    pub mic: Option<&'a str>,
    pub height: i32,
    pub mirror: bool,
    pub mic_on: bool,
    pub floating: bool,
    /// Record to this file (MP4) when set.
    pub record_to: Option<&'a Path>,
}

pub struct CamPipeline {
    pub pipeline: gst::Pipeline,
    pub view: gst::Element,
    pub float: Option<gst::Element>,
}

fn esc(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl CamPipeline {
    pub fn build(c: &CamConfig) -> Result<Self, String> {
        let (caps, jpeg) = if c.camera.path == TEST_CAMERA {
            (format!("video/x-raw,width={},height={},framerate=30/1", c.height * 16 / 9, c.height), false)
        } else {
            pick_caps(&c.camera.caps, c.height)
        };
        let source = if c.camera.path == TEST_CAMERA {
            "videotestsrc is-live=true pattern=smpte".to_string()
        } else {
            format!("v4l2src device={}", esc(&c.camera.path))
        };
        let hw = has("vajpegdec") && has("vapostproc");
        let dec = match (jpeg, hw) {
            (true, true) => "vajpegdec",
            (true, false) => "jpegdec ! videoconvert",
            (false, _) => "videoconvert",
        };
        // Preview at most 720p. With VA-API the GPU scales and mirrors, and GTK gets the
        // frames as DMABuf: nothing is copied back to RAM.
        let ph = c.height.min(720);
        let pw = ph * 16 / 9;
        let dir = if c.mirror { "horiz" } else { "identity" };
        let gpu = hw && jpeg && std::env::var_os("GRAB_SYSMEM").is_none();
        let preview = |name: &str, w: i32, h: i32| {
            if gpu {
                format!("vapostproc name={name} video-direction={dir} ! video/x-raw(memory:DMABuf),width={w},height={h}")
            } else {
                format!("videoscale ! videoconvert ! video/x-raw,width={w},height={h} ! videoflip name={name} video-direction={dir}")
            }
        };
        let mut d = format!(
            "{source} ! {caps} ! {dec} ! tee name=t \
             t. ! queue leaky=downstream max-size-buffers=1 ! {p} ! gtk4paintablesink name=view sync=false ",
            p = preview("flip", pw, ph)
        );
        if c.floating {
            d += &format!(
                "t. ! queue leaky=downstream max-size-buffers=1 ! {} ! gtk4paintablesink name=float sync=false ",
                preview("flip2", 960, 540)
            );
        }
        if let Some(mic) = c.mic {
            d += &format!(
                "pulsesrc name=mic device={m} mute={mute} ! audioconvert ! {voice}level name=level interval=60000000 \
                 ! tee name=a a. ! queue leaky=downstream ! fakesink sync=false async=false ",
                m = esc(mic),
                mute = !c.mic_on,
                voice = voice_chain()
            );
        }
        if let Some(out) = c.record_to {
            let bitrate = if c.height >= 1080 { 8000 } else { 4000 };
            let enc = if has("vaav1enc") {
                // Frames from RAM go through vapostproc: fed directly as NV12, the AV1
                // encoder leaves the bottom rows green.
                let feed = if hw && jpeg { "" } else if has("vapostproc") { "videoconvert ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! " } else { "videoconvert ! video/x-raw,format=NV12 ! " };
                format!("{feed}vaav1enc rate-control=vbr bitrate={bitrate} target-usage=6 key-int-max=60 ! av1parse")
            } else {
                format!("videoconvert ! openh264enc bitrate={} complexity=low ! h264parse", bitrate * 1000)
            };
            d += &format!(
                "t. ! queue max-size-time=3000000000 max-size-buffers=0 max-size-bytes=0 ! {enc} ! queue \
                 ! mp4mux name=mux ! filesink location={f} ",
                f = esc(&out.to_string_lossy())
            );
            if c.mic.is_some() {
                d += "a. ! queue ! audioconvert ! audioresample ! opusenc bitrate=128000 ! queue ! mux. ";
            }
        }
        let pipeline = gst::parse::launch(&d)
            .map_err(|e| e.to_string())?
            .downcast::<gst::Pipeline>()
            .map_err(|_| "no pipeline".to_string())?;
        let view = pipeline.by_name("view").ok_or("no view")?;
        let float = pipeline.by_name("float");
        Ok(Self { pipeline, view, float })
    }

    pub fn set_mirror(&self, on: bool) {
        for n in ["flip", "flip2"] {
            if let Some(f) = self.pipeline.by_name(n) {
                f.set_property_from_str("video-direction", if on { "horiz" } else { "identity" });
            }
        }
    }

    pub fn set_mic(&self, on: bool) {
        if let Some(m) = self.pipeline.by_name("mic") {
            m.set_property("mute", !on);
        }
    }
}

/// Voice clean-up for the microphone: mono, high-pass, strong noise suppression and
/// an adaptive digital gain with a limiter, so a quiet or hot laptop mic ends up at a
/// steady level without clipping. Empty when webrtcdsp is missing.
fn voice_chain() -> &'static str {
    if !has("webrtcdsp") {
        return "";
    }
    "audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=1 \
     ! webrtcdsp echo-cancel=false noise-suppression-level=very-high high-pass-filter=true \
       gain-control=true gain-control-mode=adaptive-digital target-level-dbfs=3 \
       compression-gain-db=9 limiter=true ! audioconvert ! "
}

/// Peak level (0..1) from a `level` element message.
pub fn level_of(s: &gst::StructureRef) -> Option<f64> {
    let rms = s.get::<glib::ValueArray>("rms").ok()?;
    let db = rms.iter().filter_map(|v| v.get::<f64>().ok()).fold(f64::MIN, f64::max);
    Some(((db + 55.0) / 50.0).clamp(0.0, 1.0))
}

/* ---------- player ---------- */

pub fn player(path: &Path) -> Result<(gst::Element, gst::Element), String> {
    let sink = gst::ElementFactory::make("gtk4paintablesink").build().map_err(|e| e.to_string())?;
    let uri = glib::filename_to_uri(path, None).map_err(|e| e.to_string())?;
    let playbin = gst::ElementFactory::make("playbin3")
        .property("uri", uri.as_str())
        .property("video-sink", &sink)
        .build()
        .or_else(|_| gst::ElementFactory::make("playbin").property("uri", uri.as_str()).property("video-sink", &sink).build())
        .map_err(|e| e.to_string())?;
    Ok((playbin, sink))
}

/* ---------- thumbnails ---------- */

/// (png bytes, duration in seconds) of a frame near the start of a video.
pub fn thumbnail(path: &Path) -> Option<(Vec<u8>, f64)> {
    let uri = glib::filename_to_uri(path, None).ok()?;
    let d = format!(
        "uridecodebin uri={} ! videoconvert ! videoscale ! video/x-raw,width=280,height=158,pixel-aspect-ratio=1/1 \
         ! fakesink name=s enable-last-sample=true",
        esc(uri.as_str())
    );
    let p = gst::parse::launch(&d).ok()?.downcast::<gst::Pipeline>().ok()?;
    let sink = p.by_name("s")?;
    let _ = p.set_state(gst::State::Paused);
    let ok = p.state(gst::ClockTime::from_seconds(5)).0.is_ok();
    let mut result = None;
    if ok {
        let dur = p.query_duration::<gst::ClockTime>().map(|d| d.seconds_f64()).unwrap_or(0.0);
        if dur > 1.0 {
            let _ = p.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, gst::ClockTime::from_mseconds(300));
            let _ = p.state(gst::ClockTime::from_seconds(5));
        }
        if let Some(sample) = sink.property::<Option<gst::Sample>>("last-sample") {
            if let Ok(png) = gst_video::convert_sample(&sample, &gst::Caps::builder("image/png").build(), Some(gst::ClockTime::from_seconds(3))) {
                if let Some(buf) = png.buffer() {
                    if let Ok(map) = buf.map_readable() {
                        result = Some((map.as_slice().to_vec(), dur));
                    }
                }
            }
        }
    }
    let _ = p.set_state(gst::State::Null);
    result
}

/* ---------- screen recording ---------- */

pub struct ScreenRec {
    child: Child,
    pub tmp: PathBuf,
}

fn focused_output() -> Option<String> {
    let out = Command::new("niri").args(["msg", "-j", "focused-output"]).output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?;
    let i = s.find("\"name\":\"")? + 8;
    Some(s[i..].split('"').next()?.to_string())
}

impl ScreenRec {
    /// `base` has no extension: AV1 on the GPU goes to .mp4, the VP8 fallback to .webm.
    pub fn start(base: &Path, mic: Option<&str>, hw: bool) -> std::io::Result<Self> {
        let tmp = base.with_extension(if hw { "mp4" } else { "webm" });
        let mut cmd = Command::new("wf-recorder");
        cmd.arg("-y");
        if hw {
            cmd.args(["-c", "av1_vaapi", "-d", "/dev/dri/renderD128"]);
        } else {
            cmd.args(["-c", "libvpx", "-p", "deadline=realtime", "-p", "cpu-used=8", "-p", "b=6M"]);
        }
        if let Some(o) = focused_output() {
            cmd.args(["-o", &o]);
        }
        if let Some(m) = mic {
            cmd.arg(format!("--audio={m}")).args(["-C", "libopus"]);
        }
        cmd.arg("-f").arg(&tmp).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        Ok(Self { child: cmd.spawn()?, tmp })
    }

    /// Still running after starting? (false if the encoder was refused).
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Ask wf-recorder to finish the file, then wait for it (blocking).
    pub fn stop(mut self) -> PathBuf {
        let _ = Command::new("kill").args(["-INT", &self.child.id().to_string()]).status();
        let _ = self.child.wait();
        self.tmp
    }
}

/* ---------- camera picture controls (V4L2) ---------- */

const BRIGHTNESS: u32 = 0x0098_0900;
const CONTRAST: u32 = 0x0098_0901;
const SATURATION: u32 = 0x0098_0902;
pub const EXPOSURE: u32 = 0x009a_0902;
const AUTO_EXPOSURE: u32 = 0x009a_0901;
const AUTO_EXPOSURE_MANUAL: i32 = 1;
/// Longer than 1/30 s (in 100 µs units) would drop the frame rate.
const EXPOSURE_MAX: i32 = 333;

const VIDIOC_G_CTRL: u64 = 0xc008_561b;
const VIDIOC_S_CTRL: u64 = 0xc008_561c;
const VIDIOC_QUERYCTRL: u64 = 0xc044_5624;
const CTRL_FLAG_DISABLED: u32 = 0x0001;

#[repr(C)]
struct QueryCtrl {
    id: u32,
    kind: u32,
    name: [u8; 32],
    minimum: i32,
    maximum: i32,
    step: i32,
    default_value: i32,
    flags: u32,
    reserved: [u32; 2],
}

#[repr(C)]
struct Control {
    id: u32,
    value: i32,
}

pub struct Ctrl {
    pub id: u32,
    pub label: &'static str,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub value: i32,
}

fn open_dev(path: &str) -> Option<std::fs::File> {
    if path == TEST_CAMERA {
        return None;
    }
    std::fs::OpenOptions::new().read(true).write(true).open(path).ok()
}

fn ioctl<T>(f: &std::fs::File, req: u64, arg: &mut T) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `arg` is the #[repr(C)] struct the request expects and outlives the call.
    unsafe { libc::ioctl(f.as_raw_fd(), req as _, arg as *mut T) == 0 }
}

fn query(f: &std::fs::File, id: u32) -> Option<QueryCtrl> {
    // SAFETY: an all-zero QueryCtrl is a valid value (plain integers).
    let mut q: QueryCtrl = unsafe { std::mem::zeroed() };
    q.id = id;
    (ioctl(f, VIDIOC_QUERYCTRL, &mut q) && q.flags & CTRL_FLAG_DISABLED == 0).then_some(q)
}

fn write_ctrl(f: &std::fs::File, id: u32, value: i32) -> bool {
    ioctl(f, VIDIOC_S_CTRL, &mut Control { id, value })
}

/// Brightness, contrast, saturation and exposure, for those the camera has.
/// Set straight on the sensor, so they cost nothing per frame.
pub fn controls(path: &str) -> Vec<Ctrl> {
    let Some(f) = open_dev(path) else { return Vec::new() };
    [(BRIGHTNESS, "Brillo"), (CONTRAST, "Contraste"), (SATURATION, "Saturación"), (EXPOSURE, "Exposición")]
        .into_iter()
        .filter_map(|(id, label)| {
            let q = query(&f, id)?;
            let mut c = Control { id, value: q.default_value };
            ioctl(&f, VIDIOC_G_CTRL, &mut c);
            let max = if id == EXPOSURE { q.maximum.min(EXPOSURE_MAX).max(q.minimum) } else { q.maximum };
            Some(Ctrl { id, label, min: q.minimum, max, step: q.step.max(1), default: q.default_value, value: c.value.clamp(q.minimum, max) })
        })
        .collect()
}

/// Sets a control; exposure first switches the camera to manual exposure.
pub fn set_control(path: &str, id: u32, value: i32) {
    if let Some(f) = open_dev(path) {
        if id == EXPOSURE {
            write_ctrl(&f, AUTO_EXPOSURE, AUTO_EXPOSURE_MANUAL);
        }
        write_ctrl(&f, id, value);
    }
}

/// Back to the camera's default (automatic) exposure.
pub fn auto_exposure(path: &str) {
    if let Some(f) = open_dev(path) {
        if let Some(q) = query(&f, AUTO_EXPOSURE) {
            write_ctrl(&f, AUTO_EXPOSURE, q.default_value);
        }
    }
}
