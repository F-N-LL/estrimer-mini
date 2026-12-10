//! Estrimer Mini: record yourself (camera, photo or screen) with a floating camera
//! for screencasts. GTK4 + GStreamer; video is AV1 encoded on the GPU (VA-API).
mod media;

use gst::prelude::*;
use gtk::{gdk, gio, glib, prelude::*};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use media::{CamConfig, CamPipeline, Camera, Mic, ScreenRec};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const APP_ID: &str = "io.github.fnll.EstrimerMini";
const FLOAT_SIZES: [i32; 3] = [240, 320, 480];

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Video,
    Photo,
    Screen,
}

/* ---------- preferences ---------- */

struct Prefs {
    cam: String,
    mic: String,
    res: i32,
    mirror: bool,
    countdown: bool,
    mic_on: bool,
    mode: Mode,
    float_on: bool,
    float_size: usize,
    /// 2 = the floating camera shows the centre of the frame at twice the size.
    float_zoom: u8,
    float_x: i32,
    float_y: i32,
    /// Camera controls the user changed (V4L2 id, value); an exposure entry means manual exposure.
    ctrls: Vec<(u32, i32)>,
}

fn prefs_path() -> PathBuf {
    glib::user_config_dir().join("estrimer-mini").join("prefs")
}

impl Prefs {
    fn load() -> Self {
        let mut p = Prefs {
            cam: String::new(),
            mic: String::new(),
            res: 720,
            mirror: true,
            countdown: false,
            mic_on: true,
            mode: Mode::Video,
            float_on: false,
            float_size: 1,
            float_zoom: 1,
            float_x: -1,
            float_y: -1,
            ctrls: Vec::new(),
        };
        let text = std::fs::read_to_string(prefs_path()).unwrap_or_default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let b = v == "1";
            match k {
                "cam" => p.cam = v.into(),
                "mic" => p.mic = v.into(),
                "res" => p.res = v.parse().unwrap_or(720),
                "mirror" => p.mirror = b,
                "countdown" => p.countdown = b,
                "mic_on" => p.mic_on = b,
                "mode" => p.mode = match v { "photo" => Mode::Photo, "screen" => Mode::Screen, _ => Mode::Video },
                "float_on" => p.float_on = b,
                "float_size" => p.float_size = v.parse().unwrap_or(1).min(2),
                "float_zoom" => p.float_zoom = if v == "2" { 2 } else { 1 },
                "float_x" => p.float_x = v.parse().unwrap_or(-1),
                "float_y" => p.float_y = v.parse().unwrap_or(-1),
                "ctrls" => {
                    p.ctrls = v
                        .split(',')
                        .filter_map(|kv| kv.split_once(':'))
                        .filter_map(|(k, v)| Some((k.parse().ok()?, v.parse().ok()?)))
                        .collect()
                }
                _ => {}
            }
        }
        p
    }

    fn save(&self) {
        let b = |x: bool| if x { "1" } else { "0" };
        let mode = match self.mode { Mode::Video => "video", Mode::Photo => "photo", Mode::Screen => "screen" };
        let text = format!(
            "cam={}\nmic={}\nres={}\nmirror={}\ncountdown={}\nmic_on={}\nmode={}\nfloat_on={}\nfloat_size={}\nfloat_zoom={}\nfloat_x={}\nfloat_y={}\nctrls={}\n",
            self.cam, self.mic, self.res, b(self.mirror), b(self.countdown), b(self.mic_on), mode,
            b(self.float_on), self.float_size, self.float_zoom, self.float_x, self.float_y,
            self.ctrls.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>().join(",")
        );
        let path = prefs_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(path, text);
    }
}

/* ---------- files ---------- */

fn videos_dir() -> PathBuf {
    let base = glib::user_special_dir(glib::UserDirectory::Videos)
        .filter(|p| *p != glib::home_dir())
        .unwrap_or_else(|| glib::home_dir().join("Videos"));
    let dir = base.join("Estrimer Mini");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn stamp() -> String {
    glib::DateTime::now_local()
        .and_then(|d| d.format("%Y-%m-%d a las %H.%M.%S"))
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "sin fecha".into())
}

fn final_path(prefix: &str, ext: &str) -> PathBuf {
    let dir = videos_dir();
    let base = format!("{prefix} {}", stamp());
    let mut p = dir.join(format!("{base}.{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{base} ({n}).{ext}"));
        n += 1;
    }
    p
}

struct Item {
    name: String,
    path: PathBuf,
    mtime: u64,
}

fn list_items() -> Vec<Item> {
    let mut items: Vec<Item> = std::fs::read_dir(videos_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let ext = Path::new(&name).extension()?.to_str()?.to_ascii_lowercase();
            if name.starts_with('.') || !["mp4", "webm", "mkv", "png"].contains(&ext.as_str()) {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
            Some(Item { name, path: e.path(), mtime })
        })
        .collect();
    items.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    items
}

fn is_photo(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".png")
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn notify(body: &str) {
    let _ = std::process::Command::new("notify-send").args(["-a", "Estrimer Mini", "Estrimer Mini", body]).spawn();
}

/* ---------- state ---------- */

enum Rec {
    Idle,
    Camera { tmp: PathBuf, start: Instant },
    Screen { rec: ScreenRec, start: Instant },
    /// Waiting for the camera pipeline's EOS; holds the file being finished.
    Stopping(Option<PathBuf>),
}

struct Player {
    playbin: gst::Element,
    _watch: gst::bus::BusWatchGuard,
    tick: glib::SourceId,
}

#[derive(Default)]
struct Thumb {
    texture: Option<gdk::Texture>,
    label: String,
}

struct State {
    prefs: Prefs,
    cams: Vec<Camera>,
    mics: Vec<Mic>,
    cam: Option<CamPipeline>,
    cam_watch: Option<gst::bus::BusWatchGuard>,
    rec: Rec,
    busy: bool,
    player: Option<Player>,
    selected: Option<String>,
    items: Vec<Item>,
    tick: Option<glib::SourceId>,
    toast: Option<glib::SourceId>,
    thumbs: HashMap<String, Thumb>,
    quit_after_save: bool,
}

struct Ui {
    app: gtk::Application,
    window: gtk::ApplicationWindow,
    float_win: gtk::Window,
    float_pic: gtk::Picture,
    stack: gtk::Stack,
    view: gtk::Picture,
    play_pic: gtk::Picture,
    still: gtk::Picture,
    badge: gtk::Box,
    badge_time: gtk::Label,
    countdown: gtk::Label,
    flash: gtk::Box,
    message: gtk::Label,
    shutter: gtk::Button,
    mode_btns: [gtk::Button; 3],
    cam_dd: gtk::DropDown,
    mic_dd: gtk::DropDown,
    res_dd: gtk::DropDown,
    mirror_btn: gtk::Button,
    count_btn: gtk::Button,
    mic_btn: gtk::Button,
    float_btn: gtk::Button,
    cam_set_btn: gtk::MenuButton,
    cam_set: gtk::Box,
    meter: gtk::Box,
    timer: gtk::Label,
    controls: gtk::Box,
    playbar: gtk::Box,
    play_btn: gtk::Button,
    seek: gtk::Scale,
    ptime: gtk::Label,
    vid_only: [gtk::Widget; 2],
    count_lbl: gtk::Label,
    thumbs: gtk::Box,
    empty: gtk::Label,
    toast: gtk::Label,
    filling: Cell<bool>,
    st: RefCell<State>,
}

type U = Rc<Ui>;

/* ---------- small widget helpers ---------- */

fn button(label: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::with_label(label);
    b.set_tooltip_text(Some(tip));
    b.set_valign(gtk::Align::Center);
    b
}

fn set_on(b: &gtk::Button, on: bool) {
    if on { b.add_css_class("on") } else { b.remove_css_class("on") }
}

fn dropdown(tip: &str) -> gtk::DropDown {
    let d = gtk::DropDown::from_strings(&[]);
    d.set_tooltip_text(Some(tip));
    d.set_valign(gtk::Align::Center);
    d
}

fn short(label: &str) -> String {
    let l = label.trim();
    if l.chars().count() > 18 { format!("{}…", l.chars().take(17).collect::<String>()) } else { l.into() }
}

fn row(children: &[&gtk::Widget]) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    b.set_valign(gtk::Align::Center);
    for c in children {
        b.append(*c);
    }
    b
}

/* ---------- build ---------- */

fn build(app: &gtk::Application) -> U {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Estrimer Mini")
        .default_width(1120)
        .default_height(780)
        .build();
    window.add_css_class("grab");

    // Title bar
    let tb = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tb.add_css_class("titlebar");
    for (i, w) in [gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast::<gtk::Widget>(),
                   gtk::Label::new(Some("Estrimer Mini")).upcast(),
                   gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast()].into_iter().enumerate() {
        if i != 1 {
            w.add_css_class("stripes");
            w.set_hexpand(true);
            w.set_valign(gtk::Align::Center);
        }
        tb.append(&w);
    }
    let handle = gtk::WindowHandle::new();
    handle.set_child(Some(&tb));
    window.set_titlebar(Some(&handle));

    // Stage
    let view = gtk::Picture::new();
    let play_pic = gtk::Picture::new();
    let still = gtk::Picture::new();
    for p in [&view, &play_pic, &still] {
        p.set_content_fit(gtk::ContentFit::Contain);
        p.set_can_shrink(true);
    }
    let stack = gtk::Stack::new();
    stack.add_named(&view, Some("live"));
    stack.add_named(&play_pic, Some("play"));
    stack.add_named(&still, Some("still"));

    let badge = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    badge.add_css_class("badge");
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("dot");
    dot.set_valign(gtk::Align::Center);
    let badge_time = gtk::Label::new(Some("00:00"));
    badge.append(&dot);
    badge.append(&badge_time);
    badge.set_halign(gtk::Align::Start);
    badge.set_valign(gtk::Align::Start);
    badge.set_visible(false);

    let countdown = gtk::Label::new(Some("3"));
    countdown.add_css_class("countdown");
    countdown.set_halign(gtk::Align::Center);
    countdown.set_valign(gtk::Align::Center);
    countdown.set_visible(false);

    let flash = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    flash.add_css_class("flash");
    flash.set_can_target(false);

    let message = gtk::Label::new(Some("Conectando con la cámara…"));
    message.add_css_class("message");
    message.set_justify(gtk::Justification::Center);
    message.set_wrap(true);
    message.set_halign(gtk::Align::Center);
    message.set_valign(gtk::Align::Center);
    message.set_visible(false);

    let screen = gtk::Overlay::new();
    screen.add_css_class("screen");
    screen.set_child(Some(&stack));
    for w in [badge.upcast_ref::<gtk::Widget>(), countdown.upcast_ref(), flash.upcast_ref(), message.upcast_ref()] {
        screen.add_overlay(w);
    }
    screen.set_overflow(gtk::Overflow::Hidden);
    let frame = gtk::AspectFrame::new(0.5, 0.5, 16.0 / 9.0, false);
    frame.set_child(Some(&screen));
    frame.set_vexpand(true);
    let stage = gtk::Box::new(gtk::Orientation::Vertical, 0);
    stage.add_css_class("stage");
    stage.set_vexpand(true);
    stage.append(&frame);

    // Controls
    let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    mode_box.add_css_class("mode");
    let mode_btns = [
        button("Vídeo", "Grabar vídeo con la cámara (F cambia de modo)"),
        button("Foto", "Hacer una foto (F cambia de modo)"),
        button("Pantalla", "Grabar la pantalla (F cambia de modo)"),
    ];
    for b in &mode_btns {
        mode_box.append(b);
    }
    mode_box.set_valign(gtk::Align::Center);
    let cam_dd = dropdown("Cámara");
    let mic_dd = dropdown("Micrófono");
    let res_dd = gtk::DropDown::from_strings(&["720p", "1080p"]);
    res_dd.set_tooltip_text(Some("Calidad de la cámara"));
    res_dd.set_valign(gtk::Align::Center);

    let shutter = gtk::Button::new();
    shutter.add_css_class("shutter");
    shutter.set_valign(gtk::Align::Center);
    shutter.set_halign(gtk::Align::Center);
    let sdot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    sdot.add_css_class("dot");
    sdot.set_halign(gtk::Align::Center);
    sdot.set_valign(gtk::Align::Center);
    shutter.set_child(Some(&sdot));

    let mirror_btn = button("Espejo", "Espejo (E)");
    let count_btn = button("3 s", "Cuenta atrás de 3 s (T)");
    let mic_btn = button("Mic", "Micrófono (M)");
    let float_btn = button("Flotante", "Cámara flotante sobre la pantalla (C): un clic la muestra, otro hace zoom ×2, otro la quita. Arrástrala; rueda o doble clic cambia el tamaño");
    let meter = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    meter.add_css_class("meter");
    meter.set_valign(gtk::Align::Center);
    for _ in 0..10 {
        meter.append(&gtk::Box::new(gtk::Orientation::Horizontal, 0));
    }
    let timer = gtk::Label::new(Some("00:00"));
    timer.add_css_class("timer");
    timer.set_xalign(1.0);

    // Two rows so nothing ever runs under the shutter: modes | shutter | toggles,
    // then devices and the level meter.
    let toggles = row(&[mirror_btn.upcast_ref(), count_btn.upcast_ref(), mic_btn.upcast_ref(), float_btn.upcast_ref()]);
    toggles.set_halign(gtk::Align::End);
    mode_box.set_halign(gtk::Align::Start);
    let top = gtk::CenterBox::new();
    top.set_start_widget(Some(&mode_box));
    top.set_center_widget(Some(&shutter));
    top.set_end_widget(Some(&toggles));
    shutter.set_margin_start(16);
    shutter.set_margin_end(16);
    // Camera picture settings in a popover, so the window keeps its size.
    let cam_set = gtk::Box::new(gtk::Orientation::Vertical, 8);
    cam_set.add_css_class("cam-settings");
    let cam_pop = gtk::Popover::new();
    cam_pop.set_has_arrow(false);
    cam_pop.set_position(gtk::PositionType::Top);
    cam_pop.set_child(Some(&cam_set));
    let cam_set_btn = gtk::MenuButton::new();
    cam_set_btn.set_label("Ajustes");
    cam_set_btn.set_tooltip_text(Some("Ajustes de la cámara: brillo, contraste, saturación y exposición (A)"));
    cam_set_btn.set_valign(gtk::Align::Center);
    cam_set_btn.set_popover(Some(&cam_pop));
    let devices = row(&[cam_dd.upcast_ref(), cam_set_btn.upcast_ref(), mic_dd.upcast_ref(), res_dd.upcast_ref()]);
    devices.set_hexpand(true);
    let bottom = row(&[devices.upcast_ref(), meter.upcast_ref(), timer.upcast_ref()]);
    let controls = gtk::Box::new(gtk::Orientation::Vertical, 8);
    controls.add_css_class("controls");
    controls.append(&top);
    controls.append(&bottom);

    // Playback bar
    let back_btn = button("← Cámara", "Volver a la cámara (Esc)");
    let play_btn = button("Reproducir", "Reproducir o pausar (espacio)");
    // Same width for "Reproducir" and "Pausa", so toggling does not shift the bar.
    if let Some(l) = play_btn.child().and_downcast::<gtk::Label>() {
        l.set_width_chars(10);
    }
    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
    seek.set_draw_value(false);
    seek.set_hexpand(true);
    seek.set_size_request(80, -1);
    let ptime = gtk::Label::new(Some("00:00 / 00:00"));
    ptime.add_css_class("timer");
    let reveal_btn = button("Mostrar en carpeta", "Abrir la carpeta con el archivo seleccionado");
    let trash_btn = button("Tirar a la papelera", "Mover a la papelera");
    let pl = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pl.append(&back_btn);
    pl.append(&play_btn);
    let pc = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pc.append(&seek);
    pc.append(&ptime);
    pc.set_size_request(160, -1);
    pc.set_margin_start(16);
    pc.set_margin_end(16);
    let pr = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pr.append(&reveal_btn);
    pr.append(&trash_btn);
    // A plain box, not a CenterBox: centring makes the minimum width twice the
    // widest side, wider than a niri column, so the window grew.
    let playbar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    playbar.add_css_class("controls");
    pc.set_hexpand(true);
    playbar.append(&pl);
    playbar.append(&pc);
    playbar.append(&pr);
    playbar.set_visible(false);

    // Filmstrip
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    head.add_css_class("strip-head");
    let t1 = gtk::Label::new(Some("Grabaciones"));
    t1.add_css_class("title");
    let count_lbl = gtk::Label::new(Some(" · 0"));
    let folder_btn = gtk::Button::with_label("Abrir carpeta");
    folder_btn.add_css_class("link");
    folder_btn.set_hexpand(true);
    folder_btn.set_halign(gtk::Align::End);
    folder_btn.set_valign(gtk::Align::Center);
    head.append(&t1);
    head.append(&count_lbl);
    head.append(&folder_btn);
    let thumbs = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    thumbs.add_css_class("thumbs");
    let empty = gtk::Label::new(Some("Aún no hay grabaciones. Pulsa espacio para empezar."));
    empty.add_css_class("empty");
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    scroller.set_min_content_height(104);
    scroller.set_child(Some(&thumbs));
    let strip = gtk::Box::new(gtk::Orientation::Vertical, 0);
    strip.add_css_class("strip");
    strip.append(&head);
    strip.append(&scroller);

    let main = gtk::Box::new(gtk::Orientation::Vertical, 0);
    main.append(&stage);
    main.append(&controls);
    main.append(&playbar);
    main.append(&strip);
    let toast = gtk::Label::new(None);
    toast.add_css_class("toast");
    toast.set_halign(gtk::Align::Center);
    toast.set_valign(gtk::Align::End);
    toast.set_can_target(false);
    toast.set_visible(false);
    let root = gtk::Overlay::new();
    root.set_child(Some(&main));
    root.add_overlay(&toast);
    window.set_child(Some(&root));

    // Floating camera (layer-shell overlay, above every window, on screen recordings too)
    let float_win = gtk::Window::new();
    float_win.set_application(Some(app));
    float_win.add_css_class("grab");
    float_win.add_css_class("float");
    float_win.set_decorated(false);
    if gtk4_layer_shell::is_supported() {
        float_win.init_layer_shell();
        float_win.set_layer(Layer::Overlay);
        float_win.set_namespace(Some("estrimer-mini"));
        float_win.set_keyboard_mode(KeyboardMode::None);
        float_win.set_anchor(Edge::Top, true);
        float_win.set_anchor(Edge::Left, true);
    }
    let float_pic = gtk::Picture::new();
    float_pic.set_content_fit(gtk::ContentFit::Cover);
    float_pic.set_can_shrink(true);
    let float_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    float_frame.add_css_class("float-frame");
    float_frame.append(&float_pic);
    float_frame.set_overflow(gtk::Overflow::Hidden);
    float_win.set_child(Some(&float_frame));

    let u = Rc::new(Ui {
        app: app.clone(),
        window,
        float_win,
        float_pic,
        stack,
        view,
        play_pic,
        still,
        badge,
        badge_time,
        countdown,
        flash,
        message,
        shutter,
        mode_btns,
        cam_dd,
        mic_dd,
        res_dd,
        mirror_btn,
        count_btn,
        mic_btn,
        float_btn,
        cam_set_btn,
        cam_set,
        meter,
        timer,
        controls,
        playbar,
        vid_only: [play_btn.clone().upcast(), pc.clone().upcast()],
        play_btn,
        seek,
        ptime,
        count_lbl,
        thumbs,
        empty,
        toast,
        filling: Cell::new(false),
        st: RefCell::new(State {
            prefs: Prefs::load(),
            cams: vec![],
            mics: vec![],
            cam: None,
            cam_watch: None,
            rec: Rec::Idle,
            busy: false,
            player: None,
            selected: None,
            items: vec![],
            tick: None,
            toast: None,
            thumbs: HashMap::new(),
            quit_after_save: false,
        }),
    });
    wire(&u, back_btn, reveal_btn, trash_btn, folder_btn, float_frame);
    u
}

/* ---------- theme ---------- */

fn apply_theme(u: &U) {
    let dark = gtk::Settings::default()
        .map(|s| s.gtk_interface_color_scheme() == gtk::InterfaceColorScheme::Dark)
        .unwrap_or(false);
    for w in [u.window.upcast_ref::<gtk::Widget>(), u.float_win.upcast_ref()] {
        if dark { w.add_css_class("dark") } else { w.remove_css_class("dark") }
    }
}

/* ---------- camera ---------- */

fn fill_devices(u: &U) {
    u.filling.set(true);
    let mut st = u.st.borrow_mut();
    st.cams = media::cameras();
    st.mics = media::mics();
    if st.prefs.mic.is_empty() || !st.mics.iter().any(|m| m.name == st.prefs.mic) {
        let def = media::default_mic().unwrap_or_default();
        st.prefs.mic = if st.mics.iter().any(|m| m.name == def) { def } else { st.mics.first().map(|m| m.name.clone()).unwrap_or_default() };
    }
    if !st.cams.iter().any(|c| c.path == st.prefs.cam) {
        st.prefs.cam = st.cams.first().map(|c| c.path.clone()).unwrap_or_default();
    }
    let cl: Vec<String> = st.cams.iter().map(|c| short(&c.label)).collect();
    let ml: Vec<String> = st.mics.iter().map(|m| short(&m.label)).collect();
    u.cam_dd.set_model(Some(&gtk::StringList::new(&cl.iter().map(|s| s.as_str()).collect::<Vec<_>>())));
    u.mic_dd.set_model(Some(&gtk::StringList::new(&ml.iter().map(|s| s.as_str()).collect::<Vec<_>>())));
    if let Some(i) = st.cams.iter().position(|c| c.path == st.prefs.cam) {
        u.cam_dd.set_selected(i as u32);
    }
    if let Some(i) = st.mics.iter().position(|m| m.name == st.prefs.mic) {
        u.mic_dd.set_selected(i as u32);
    }
    u.cam_dd.set_sensitive(st.cams.len() > 1);
    u.mic_dd.set_sensitive(st.mics.len() > 1);
    u.res_dd.set_selected(if st.prefs.res >= 1080 { 1 } else { 0 });
    drop(st);
    u.filling.set(false);
}

fn stop_camera(u: &U) {
    let mut st = u.st.borrow_mut();
    st.cam_watch = None;
    if let Some(c) = st.cam.take() {
        let _ = c.pipeline.set_state(gst::State::Null);
    }
    drop(st);
    u.view.set_paintable(None::<&gdk::Paintable>);
    u.float_pic.set_paintable(None::<&gdk::Paintable>);
    set_meter(u, 0.0);
}

/// Whether the camera has to run: visible preview, floating camera, or recording.
fn camera_needed(u: &U) -> bool {
    let st = u.st.borrow();
    let previewing = st.player.is_none() && st.selected.is_none() && u.window.is_visible() && st.prefs.mode != Mode::Screen;
    previewing || st.prefs.float_on || matches!(st.rec, Rec::Camera { .. })
}

fn start_camera(u: &U, record_to: Option<&Path>) -> bool {
    stop_camera(u);
    if record_to.is_none() && !camera_needed(u) {
        return true;
    }
    let built = {
        let st = u.st.borrow();
        let Some(camera) = st.cams.iter().find(|c| c.path == st.prefs.cam) else {
            drop(st);
            show_message(u, Some("No hay ninguna cámara conectada."));
            return false;
        };
        let mic = (!st.prefs.mic.is_empty()).then_some(st.prefs.mic.as_str());
        CamPipeline::build(&CamConfig {
            camera,
            mic,
            height: st.prefs.res,
            mirror: st.prefs.mirror,
            mic_on: st.prefs.mic_on,
            floating: st.prefs.float_on,
            record_to,
        })
    };
    let cam = match built {
        Ok(c) => c,
        Err(e) => {
            show_message(u, Some(&format!("No se puede usar la cámara.\n{e}")));
            return false;
        }
    };
    let paintable = cam.view.property::<gdk::Paintable>("paintable");
    u.view.set_paintable(Some(&paintable));
    if let Some(f) = &cam.float {
        u.float_pic.set_paintable(Some(&f.property::<gdk::Paintable>("paintable")));
    }
    let weak = Rc::downgrade(u);
    let watch = cam.pipeline.bus().unwrap().add_watch_local(move |_, msg| {
        if let Some(u) = weak.upgrade() {
            on_cam_message(&u, msg);
        }
        glib::ControlFlow::Continue
    });
    if cam.pipeline.set_state(gst::State::Playing).is_err() {
        show_message(u, Some("No se puede abrir la cámara. ¿La está usando otra aplicación?"));
        let _ = cam.pipeline.set_state(gst::State::Null);
        return false;
    }
    show_message(u, None);
    {
        let mut st = u.st.borrow_mut();
        st.cam_watch = watch.ok();
        st.cam = Some(cam);
    }
    apply_cam_settings(u);
    true
}

/* ---------- camera picture settings ---------- */

/// Puts the saved controls back on the camera and rebuilds the panel.
fn apply_cam_settings(u: &U) {
    let (path, ctrls) = {
        let st = u.st.borrow();
        (st.prefs.cam.clone(), st.prefs.ctrls.clone())
    };
    for (id, v) in ctrls {
        media::set_control(&path, id, v);
    }
    fill_cam_settings(u);
}

fn remember_ctrl(u: &U, id: u32, value: Option<i32>) {
    let mut st = u.st.borrow_mut();
    st.prefs.ctrls.retain(|(k, _)| *k != id);
    if let Some(v) = value {
        st.prefs.ctrls.push((id, v));
    }
    st.prefs.save();
}

/// Exposure is automatic until Auto is turned off; only then does the slider work.
/// The slider is logarithmic (each step changes brightness by the same amount)
/// and shows the shutter time.
fn exposure_row(u: &U, grid: &gtk::Grid, row: i32, c: &media::Ctrl, path: &str, manual: bool) {
    let (lo, hi) = (c.min.max(1) as f64, c.max as f64);
    let to_pos = move |v: i32| ((v as f64).max(lo) / lo).ln() / (hi / lo).ln();
    let to_val = move |p: f64| (lo * (hi / lo).powf(p)).round() as i32;
    let show = |l: &gtk::Label, manual: bool, v: i32| {
        l.set_label(&if manual { format!("1/{:.0} s", 10000.0 / v as f64) } else { "auto".into() })
    };
    let label = gtk::Label::new(Some(c.label));
    label.set_xalign(0.0);
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
    scale.set_draw_value(false);
    scale.set_size_request(200, -1);
    scale.set_value(to_pos(c.value));
    scale.set_sensitive(manual);
    let value = gtk::Label::new(None);
    value.add_css_class("timer");
    value.set_width_chars(9);
    value.set_xalign(1.0);
    show(&value, manual, c.value);
    let auto = button("Auto", "Exposición automática; desactívala para fijarla a mano");
    scale.set_tooltip_text(Some("Más de 1/30 s aclara con poca luz pero baja los fotogramas por segundo"));
    set_on(&auto, !manual);
    grid.attach(&label, 0, row, 1, 1);
    grid.attach(&scale, 1, row, 1, 1);
    grid.attach(&value, 2, row, 1, 1);
    grid.attach(&auto, 3, row, 1, 1);
    {
        let (weak, path, value) = (Rc::downgrade(u), path.to_string(), value.clone());
        scale.connect_value_changed(move |s| {
            let Some(u) = weak.upgrade() else { return };
            let v = to_val(s.value());
            media::set_control(&path, media::EXPOSURE, v);
            remember_ctrl(&u, media::EXPOSURE, Some(v));
            show(&value, true, v);
        });
    }
    let (weak, path) = (Rc::downgrade(u), path.to_string());
    auto.connect_clicked(move |b| {
        let Some(u) = weak.upgrade() else { return };
        let to_manual = b.has_css_class("on");
        if to_manual {
            let v = to_val(scale.value());
            media::set_control(&path, media::EXPOSURE, v);
            remember_ctrl(&u, media::EXPOSURE, Some(v));
            show(&value, true, v);
        } else {
            media::auto_exposure(&path);
            remember_ctrl(&u, media::EXPOSURE, None);
            show(&value, false, 0);
        }
        scale.set_sensitive(to_manual);
        set_on(b, !to_manual);
    });
}

fn fill_cam_settings(u: &U) {
    while let Some(c) = u.cam_set.first_child() {
        u.cam_set.remove(&c);
    }
    let (path, manual_exposure) = {
        let st = u.st.borrow();
        (st.prefs.cam.clone(), st.prefs.ctrls.iter().any(|(k, _)| *k == media::EXPOSURE))
    };
    let ctrls = media::controls(&path);
    u.cam_set_btn.set_sensitive(!ctrls.is_empty());
    let grid = gtk::Grid::new();
    grid.set_row_spacing(8);
    grid.set_column_spacing(10);
    for (i, c) in ctrls.iter().enumerate() {
        if c.id == media::EXPOSURE {
            exposure_row(u, &grid, i as i32, c, &path, manual_exposure);
            continue;
        }
        let label = gtk::Label::new(Some(c.label));
        label.set_xalign(0.0);
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, c.min as f64, c.max as f64, c.step as f64);
        scale.set_draw_value(false);
        scale.set_size_request(200, -1);
        scale.set_value(c.value as f64);
        grid.attach(&label, 0, i as i32, 1, 1);
        grid.attach(&scale, 1, i as i32, 1, 1);
        let (weak, path, id) = (Rc::downgrade(u), path.clone(), c.id);
        scale.connect_value_changed(move |s| {
            let Some(u) = weak.upgrade() else { return };
            let v = s.value().round() as i32;
            media::set_control(&path, id, v);
            remember_ctrl(&u, id, Some(v));
        });
    }
    u.cam_set.append(&grid);
    let reset = button("Restablecer", "Volver a los valores de fábrica de la cámara");
    reset.set_halign(gtk::Align::End);
    let weak = Rc::downgrade(u);
    reset.connect_clicked(move |_| {
        let Some(u) = weak.upgrade() else { return };
        let path = u.st.borrow().prefs.cam.clone();
        for c in media::controls(&path) {
            if c.id != media::EXPOSURE {
                media::set_control(&path, c.id, c.default);
            }
        }
        media::auto_exposure(&path);
        {
            let mut st = u.st.borrow_mut();
            st.prefs.ctrls.clear();
            st.prefs.save();
        }
        fill_cam_settings(&u);
    });
    u.cam_set.append(&reset);
}

fn on_cam_message(u: &U, msg: &gst::Message) {
    match msg.view() {
        gst::MessageView::Element(e) => {
            if let Some(s) = e.structure() {
                if s.name() == "level" {
                    let lvl = if u.st.borrow().prefs.mic_on { media::level_of(s).unwrap_or(0.0) } else { 0.0 };
                    set_meter(u, lvl);
                }
            }
        }
        gst::MessageView::Eos(_) => finish_camera_recording(u),
        gst::MessageView::Error(e) => {
            let recording = matches!(u.st.borrow().rec, Rec::Camera { .. } | Rec::Stopping(_));
            let text = format!("Error de la cámara:\n{}", e.error());
            stop_camera(u);
            if recording {
                stop_tick(u);
                u.st.borrow_mut().rec = Rec::Idle;
                set_recording_ui(u, false);
            }
            show_message(u, Some(&text));
        }
        _ => {}
    }
}

fn set_meter(u: &U, level: f64) {
    let lit = (level * 10.0).round() as i32;
    let mut i = 0;
    let mut c = u.meter.first_child();
    while let Some(w) = c {
        if i < lit { w.add_css_class("on") } else { w.remove_css_class("on") }
        c = w.next_sibling();
        i += 1;
    }
}

fn show_message(u: &U, text: Option<&str>) {
    match text {
        Some(t) => {
            u.message.set_text(t);
            u.message.set_visible(true);
        }
        None => u.message.set_visible(false),
    }
}

/* ---------- toast, flash, countdown ---------- */

fn toast(u: &U, text: &str) {
    u.toast.set_text(text);
    u.toast.set_visible(true);
    let mut st = u.st.borrow_mut();
    if let Some(id) = st.toast.take() {
        id.remove();
    }
    let weak = Rc::downgrade(u);
    st.toast = Some(glib::timeout_add_local_once(Duration::from_millis(2200), move || {
        if let Some(u) = weak.upgrade() {
            u.toast.set_visible(false);
            u.st.borrow_mut().toast = None;
        }
    }));
}

fn flash(u: &U) {
    u.flash.add_css_class("go");
    let f = u.flash.clone();
    glib::timeout_add_local_once(Duration::from_millis(40), move || f.remove_css_class("go"));
}

async fn countdown(u: &U) {
    if !u.st.borrow().prefs.countdown {
        return;
    }
    u.countdown.set_visible(true);
    for n in (1..=3).rev() {
        u.countdown.set_text(&n.to_string());
        glib::timeout_future(Duration::from_secs(1)).await;
    }
    u.countdown.set_visible(false);
}

/* ---------- recording ---------- */

fn start_tick(u: &U) {
    let weak = Rc::downgrade(u);
    let id = glib::timeout_add_local(Duration::from_millis(250), move || {
        let Some(u) = weak.upgrade() else { return glib::ControlFlow::Break };
        let start = match &u.st.borrow().rec {
            Rec::Camera { start, .. } | Rec::Screen { start, .. } => *start,
            _ => return glib::ControlFlow::Continue,
        };
        let t = fmt_time(start.elapsed().as_secs_f64());
        u.timer.set_text(&t);
        u.badge_time.set_text(&t);
        glib::ControlFlow::Continue
    });
    u.st.borrow_mut().tick = Some(id);
}

fn stop_tick(u: &U) {
    if let Some(id) = u.st.borrow_mut().tick.take() {
        id.remove();
    }
    u.timer.set_text("00:00");
    u.badge_time.set_text("00:00");
}

fn set_recording_ui(u: &U, on: bool) {
    u.badge.set_visible(on);
    if on {
        u.shutter.add_css_class("recording");
        u.timer.add_css_class("live");
        u.shutter.set_tooltip_text(Some("Detener (espacio)"));
    } else {
        u.shutter.remove_css_class("recording");
        u.timer.remove_css_class("live");
        update_mode_ui(u);
    }
    for w in [u.cam_dd.upcast_ref::<gtk::Widget>(), u.mic_dd.upcast_ref(), u.res_dd.upcast_ref()] {
        w.set_sensitive(!on);
    }
    for b in &u.mode_btns {
        b.set_sensitive(!on);
    }
    if !on {
        let st = u.st.borrow();
        u.cam_dd.set_sensitive(st.cams.len() > 1);
        u.mic_dd.set_sensitive(st.mics.len() > 1);
    }
}

fn shutter(u: &U) {
    let u = u.clone();
    glib::spawn_future_local(async move {
        let (mode, busy) = {
            let st = u.st.borrow();
            (st.prefs.mode, st.busy || matches!(st.rec, Rec::Stopping(_)))
        };
        if busy {
            return;
        }
        let recording = !matches!(u.st.borrow().rec, Rec::Idle);
        if recording {
            stop_recording(&u);
            return;
        }
        if u.st.borrow().player.is_some() || u.st.borrow().selected.is_some() {
            show_live(&u);
        }
        u.st.borrow_mut().busy = true;
        countdown(&u).await;
        match mode {
            Mode::Photo => take_photo(&u),
            Mode::Video => start_camera_recording(&u),
            Mode::Screen => start_screen_recording(&u).await,
        }
        u.st.borrow_mut().busy = false;
    });
}

fn stop_recording(u: &U) {
    let rec = std::mem::replace(&mut u.st.borrow_mut().rec, Rec::Stopping(None));
    match rec {
        Rec::Camera { tmp, .. } => stop_camera_recording(u, tmp),
        Rec::Screen { rec, .. } => stop_screen_recording(u, rec),
        other => u.st.borrow_mut().rec = other,
    }
}

fn start_camera_recording(u: &U) {
    let tmp = videos_dir().join(format!(".grabando-{}.mp4", std::process::id()));
    if !start_camera(u, Some(&tmp)) {
        return;
    }
    u.st.borrow_mut().rec = Rec::Camera { tmp, start: Instant::now() };
    set_recording_ui(u, true);
    start_tick(u);
}

fn stop_camera_recording(u: &U, tmp: PathBuf) {
    u.st.borrow_mut().rec = Rec::Stopping(Some(tmp));
    stop_tick(u);
    toast(u, "Guardando…");
    let pipeline = u.st.borrow().cam.as_ref().map(|c| c.pipeline.clone());
    match pipeline {
        Some(p) => {
            p.send_event(gst::event::Eos::new());
        }
        None => return finish_camera_recording(u),
    }
    // If EOS never arrives (a stuck device), finish anyway.
    let weak = Rc::downgrade(u);
    glib::timeout_add_local_once(Duration::from_secs(6), move || {
        if let Some(u) = weak.upgrade() {
            if matches!(u.st.borrow().rec, Rec::Stopping(Some(_))) {
                finish_camera_recording(&u);
            }
        }
    });
}

fn finish_camera_recording(u: &U) {
    let tmp = match std::mem::replace(&mut u.st.borrow_mut().rec, Rec::Idle) {
        Rec::Stopping(Some(tmp)) => tmp,
        other => {
            u.st.borrow_mut().rec = other;
            return;
        }
    };
    stop_camera(u);
    set_recording_ui(u, false);
    let dest = final_path("Grabación", "mp4");
    let saved = std::fs::rename(&tmp, &dest).is_ok() && std::fs::metadata(&dest).map(|m| m.len() > 1024).unwrap_or(false);
    if saved {
        toast(u, "Guardado en Vídeos/Estrimer Mini");
    } else {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&dest);
        toast(u, "No se pudo guardar la grabación");
    }
    if u.st.borrow().quit_after_save {
        u.app.quit();
        return;
    }
    start_camera(u, None);
    refresh(u);
}

fn take_photo(u: &U) {
    // The frame on screen (already mirrored like the preview), downloaded from the GPU.
    let png = u.view.paintable().and_then(|p| {
        let img = p.current_image();
        let (w, h) = (img.intrinsic_width(), img.intrinsic_height());
        if w <= 0 || h <= 0 {
            return None;
        }
        let snap = gtk::Snapshot::new();
        img.snapshot(&snap, w as f64, h as f64);
        let node = snap.to_node()?;
        let renderer = u.window.native()?.renderer()?;
        Some(renderer.render_texture(&node, None).save_to_png_bytes().to_vec())
    });
    flash(u);
    match png {
        Some(bytes) => {
            let dest = final_path("Foto", "png");
            if std::fs::write(&dest, bytes).is_ok() {
                toast(u, "Guardado en Vídeos/Estrimer Mini");
                refresh(u);
            } else {
                toast(u, "No se pudo guardar la foto");
            }
        }
        None => toast(u, "No hay imagen de la cámara"),
    }
}

async fn start_screen_recording(u: &U) {
    let (mic, float_on) = {
        let st = u.st.borrow();
        let mic = (st.prefs.mic_on && !st.prefs.mic.is_empty()).then(|| st.prefs.mic.clone());
        (mic, st.prefs.float_on)
    };
    // The window would be in the video: hide it; the floating camera stays.
    u.window.set_visible(false);
    if !float_on {
        stop_camera(u);
    }
    glib::timeout_future(Duration::from_millis(250)).await;
    let base = videos_dir().join(format!(".pantalla-{}", std::process::id()));
    let mut rec = None;
    for hw in [true, false] {
        if hw && !media::has("vaav1enc") {
            continue;
        }
        let Ok(mut r) = ScreenRec::start(&base, mic.as_deref(), hw) else { continue };
        glib::timeout_future(Duration::from_millis(700)).await;
        if r.alive() {
            rec = Some(r);
            break;
        }
        let _ = std::fs::remove_file(r.stop());
    }
    match rec {
        Some(rec) => {
            u.st.borrow_mut().rec = Rec::Screen { rec, start: Instant::now() };
            set_recording_ui(u, true);
            start_tick(u);
            notify("Grabando la pantalla. Super+G para parar.");
        }
        None => {
            u.window.set_visible(true);
            u.window.present();
            toast(u, "No se pudo grabar la pantalla (¿falta wf-recorder?)");
        }
    }
}

fn stop_screen_recording(u: &U, rec: ScreenRec) {
    stop_tick(u);
    let u = u.clone();
    glib::spawn_future_local(async move {
        let tmp = gio::spawn_blocking(move || rec.stop()).await.ok();
        u.st.borrow_mut().rec = Rec::Idle;
        set_recording_ui(&u, false);
        u.window.set_visible(true);
        u.window.present();
        let ext = tmp.as_ref().and_then(|t| t.extension()).and_then(|e| e.to_str()).unwrap_or("mp4").to_string();
        let dest = final_path("Grabación de pantalla", &ext);
        match tmp.map(|t| std::fs::rename(&t, &dest)) {
            Some(Ok(())) => toast(&u, "Guardado en Vídeos/Estrimer Mini"),
            _ => toast(&u, "No se pudo guardar la grabación"),
        }
        start_camera(&u, None);
        refresh(&u);
    });
}

/* ---------- library ---------- */

fn thumb_cache(name: &str, mtime: u64) -> PathBuf {
    let dir = glib::user_cache_dir().join("estrimer-mini");
    let _ = std::fs::create_dir_all(&dir);
    let key = glib::compute_checksum_for_string(glib::ChecksumType::Md5, &format!("{name}{mtime}")).unwrap();
    dir.join(key.as_str())
}

fn refresh(u: &U) {
    let items = list_items();
    u.count_lbl.set_text(&format!(" · {}", items.len()));
    while let Some(c) = u.thumbs.first_child() {
        u.thumbs.remove(&c);
    }
    if items.is_empty() {
        u.thumbs.append(&u.empty);
    }
    let selected = u.st.borrow().selected.clone();
    for it in &items {
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_can_shrink(true);
        let tag = gtk::Label::new(Some(if is_photo(&it.name) { "foto" } else { "…" }));
        tag.add_css_class("tag");
        tag.set_halign(gtk::Align::Start);
        tag.set_valign(gtk::Align::End);
        let ov = gtk::Overlay::new();
        ov.set_child(Some(&pic));
        ov.add_overlay(&tag);
        let b = gtk::Button::new();
        b.add_css_class("thumb");
        b.set_child(Some(&ov));
        b.set_size_request(140, 79);
        b.set_valign(gtk::Align::Center);
        b.set_tooltip_text(Some(&it.name));
        b.set_widget_name(&it.name);
        if selected.as_deref() == Some(it.name.as_str()) {
            b.add_css_class("sel");
        }
        let name = it.name.clone();
        let weak = Rc::downgrade(u);
        b.connect_clicked(move |_| {
            if let Some(u) = weak.upgrade() {
                open_item(&u, &name);
            }
        });
        u.thumbs.append(&b);
        load_thumb(u, it, &pic, &tag);
    }
    u.st.borrow_mut().items = items;
}

fn load_thumb(u: &U, it: &Item, pic: &gtk::Picture, tag: &gtk::Label) {
    let key = format!("{}:{}", it.name, it.mtime);
    if let Some(t) = u.st.borrow().thumbs.get(&key) {
        pic.set_paintable(t.texture.as_ref());
        tag.set_text(&t.label);
        return;
    }
    if is_photo(&it.name) {
        let path = it.path.clone();
        let (pic, u2) = (pic.clone(), u.clone());
        glib::spawn_future_local(async move {
            let bytes = gio::spawn_blocking(move || std::fs::read(path).ok()).await.ok().flatten();
            let tex = bytes.and_then(|b| gdk::Texture::from_bytes(&glib::Bytes::from_owned(b)).ok());
            pic.set_paintable(tex.as_ref());
            u2.st.borrow_mut().thumbs.insert(key, Thumb { texture: tex, label: "foto".into() });
        });
        return;
    }
    let cache = thumb_cache(&it.name, it.mtime);
    let path = it.path.clone();
    let (pic, tag, u2) = (pic.clone(), tag.clone(), u.clone());
    glib::spawn_future_local(async move {
        let res = gio::spawn_blocking(move || {
            let png = cache.with_extension("png");
            let dur = cache.with_extension("dur");
            if let (Ok(p), Ok(d)) = (std::fs::read(&png), std::fs::read_to_string(&dur)) {
                return Some((p, d.trim().parse::<f64>().unwrap_or(0.0)));
            }
            let (p, d) = media::thumbnail(&path)?;
            let _ = std::fs::write(&png, &p);
            let _ = std::fs::write(&dur, d.to_string());
            Some((p, d))
        })
        .await
        .ok()
        .flatten();
        let (tex, label) = match res {
            Some((p, d)) => (gdk::Texture::from_bytes(&glib::Bytes::from_owned(p)).ok(), if d > 0.0 { fmt_time(d) } else { "vídeo".into() }),
            None => (None, "vídeo".into()),
        };
        pic.set_paintable(tex.as_ref());
        tag.set_text(&label);
        u2.st.borrow_mut().thumbs.insert(key, Thumb { texture: tex, label });
    });
}

fn mark_selected(u: &U) {
    let sel = u.st.borrow().selected.clone();
    let mut c = u.thumbs.first_child();
    while let Some(w) = c {
        if Some(w.widget_name().as_str()) == sel.as_deref() { w.add_css_class("sel") } else { w.remove_css_class("sel") }
        c = w.next_sibling();
    }
}

fn stop_player(u: &U) {
    if let Some(p) = u.st.borrow_mut().player.take() {
        p.tick.remove();
        let _ = p.playbin.set_state(gst::State::Null);
    }
    u.play_pic.set_paintable(None::<&gdk::Paintable>);
}

fn open_item(u: &U, name: &str) {
    if !matches!(u.st.borrow().rec, Rec::Idle) {
        return;
    }
    stop_player(u);
    let path = videos_dir().join(name);
    u.st.borrow_mut().selected = Some(name.to_string());
    mark_selected(u);
    u.controls.set_visible(false);
    u.playbar.set_visible(true);
    show_message(u, None);
    let photo = is_photo(name);
    for w in &u.vid_only {
        w.set_visible(!photo);
    }
    if photo {
        u.still.set_filename(Some(&path));
        u.stack.set_visible_child_name("still");
    } else {
        match media::player(&path) {
            Ok((playbin, sink)) => {
                u.play_pic.set_paintable(Some(&sink.property::<gdk::Paintable>("paintable")));
                u.stack.set_visible_child_name("play");
                let weak = Rc::downgrade(u);
                let watch = playbin.bus().unwrap().add_watch_local(move |_, msg| {
                    if let Some(u) = weak.upgrade() {
                        match msg.view() {
                            gst::MessageView::Eos(_) => {
                                if let Some(p) = &u.st.borrow().player {
                                    let _ = p.playbin.set_state(gst::State::Paused);
                                    let _ = p.playbin.seek_simple(gst::SeekFlags::FLUSH, gst::ClockTime::ZERO);
                                }
                                u.play_btn.set_label("Reproducir");
                            }
                            gst::MessageView::Error(e) => toast(&u, &format!("No se puede reproducir: {}", e.error())),
                            _ => {}
                        }
                    }
                    glib::ControlFlow::Continue
                });
                let weak = Rc::downgrade(u);
                let tick = glib::timeout_add_local(Duration::from_millis(200), move || {
                    let Some(u) = weak.upgrade() else { return glib::ControlFlow::Break };
                    if let Some(p) = &u.st.borrow().player {
                        let pos = p.playbin.query_position::<gst::ClockTime>().map(|t| t.seconds_f64()).unwrap_or(0.0);
                        let dur = p.playbin.query_duration::<gst::ClockTime>().map(|t| t.seconds_f64()).unwrap_or(0.0);
                        if dur > 0.0 {
                            u.seek.set_value(pos / dur);
                        }
                        u.ptime.set_text(&format!("{} / {}", fmt_time(pos), fmt_time(dur)));
                    }
                    glib::ControlFlow::Continue
                });
                let _ = playbin.set_state(gst::State::Playing);
                u.play_btn.set_label("Pausa");
                if let Ok(w) = watch {
                    u.st.borrow_mut().player = Some(Player { playbin, _watch: w, tick });
                }
            }
            Err(e) => toast(u, &format!("No se puede reproducir: {e}")),
        }
    }
    // Nothing to preview: free the camera unless it floats on screen.
    if !u.st.borrow().prefs.float_on {
        stop_camera(u);
    }
}

fn show_live(u: &U) {
    stop_player(u);
    u.st.borrow_mut().selected = None;
    mark_selected(u);
    u.stack.set_visible_child_name("live");
    u.playbar.set_visible(false);
    u.controls.set_visible(true);
    let running = u.st.borrow().cam.is_some();
    if !running {
        start_camera(u, None);
    }
}

fn toggle_play(u: &U) {
    if let Some(p) = &u.st.borrow().player {
        let playing = p.playbin.current_state() == gst::State::Playing;
        let _ = p.playbin.set_state(if playing { gst::State::Paused } else { gst::State::Playing });
        u.play_btn.set_label(if playing { "Reproducir" } else { "Pausa" });
    }
}

fn trash_selected(u: &U) {
    let Some(name) = u.st.borrow().selected.clone() else { return };
    let idx = u.st.borrow().items.iter().position(|i| i.name == name).unwrap_or(0);
    stop_player(u);
    let file = gio::File::for_path(videos_dir().join(&name));
    if file.trash(None::<&gio::Cancellable>).is_err() {
        toast(u, "No se pudo mover a la papelera");
        return;
    }
    toast(u, "Movido a la papelera");
    refresh(u);
    let next = u.st.borrow().items.get(idx.min(u.st.borrow().items.len().saturating_sub(1))).map(|i| i.name.clone());
    match next {
        Some(n) => open_item(u, &n),
        None => show_live(u),
    }
}

fn reveal(u: &U, name: Option<String>) {
    let dir = videos_dir();
    match name {
        Some(n) => {
            let uri = glib::filename_to_uri(dir.join(n), None).map(|s| s.to_string()).unwrap_or_default();
            let _ = std::process::Command::new("gdbus")
                .args(["call", "--session", "--dest", "org.freedesktop.FileManager1", "--object-path",
                       "/org/freedesktop/FileManager1", "--method", "org.freedesktop.FileManager1.ShowItems",
                       &format!("['{uri}']"), ""])
                .stdout(std::process::Stdio::null())
                .spawn();
        }
        None => {
            let uri = glib::filename_to_uri(&dir, None).map(|s| s.to_string()).unwrap_or_default();
            let _ = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>);
        }
    }
    let _ = u;
}

/* ---------- floating camera ---------- */

fn place_float(u: &U) {
    let mut st = u.st.borrow_mut();
    let w = FLOAT_SIZES[st.prefs.float_size];
    let h = w * 9 / 16;
    u.float_pic.set_size_request(w, h);
    let (mw, mh) = gdk::Display::default()
        .and_then(|d| d.monitors().item(0))
        .and_then(|m| m.downcast::<gdk::Monitor>().ok())
        .map(|m| (m.geometry().width(), m.geometry().height()))
        .unwrap_or((1600, 1000));
    if st.prefs.float_x < 0 || st.prefs.float_y < 0 {
        st.prefs.float_x = mw - w - 32;
        st.prefs.float_y = mh - h - 32;
    }
    st.prefs.float_x = st.prefs.float_x.clamp(0, (mw - w - 6).max(0));
    st.prefs.float_y = st.prefs.float_y.clamp(0, (mh - h - 6).max(0));
    u.float_win.set_margin(Edge::Left, st.prefs.float_x);
    u.float_win.set_margin(Edge::Top, st.prefs.float_y);
}

/// Button and picture follow float_on / float_zoom.
fn float_ui(u: &U) {
    let (on, zoom) = { let st = u.st.borrow(); (st.prefs.float_on, st.prefs.float_zoom) };
    set_on(&u.float_btn, on);
    u.float_btn.set_label(if on && zoom == 2 { "Flotante ×2" } else { "Flotante" });
    if zoom == 2 { u.float_pic.add_css_class("zoom2") } else { u.float_pic.remove_css_class("zoom2") }
}

/// Flotante cycles: off → on → on at ×2 → off.
fn cycle_float(u: &U) {
    let (on, zoom) = { let st = u.st.borrow(); (st.prefs.float_on, st.prefs.float_zoom) };
    if on && zoom == 1 {
        // Zoom is drawn by GTK: no pipeline rebuild.
        let mut st = u.st.borrow_mut();
        st.prefs.float_zoom = 2;
        st.prefs.save();
        drop(st);
        float_ui(u);
    } else {
        u.st.borrow_mut().prefs.float_zoom = 1;
        set_float(u, !on);
    }
}

fn set_float(u: &U, on: bool) {
    {
        let mut st = u.st.borrow_mut();
        st.prefs.float_on = on;
        st.prefs.save();
    }
    float_ui(u);
    if on {
        place_float(u);
        u.float_win.set_visible(true);
    } else {
        u.float_win.set_visible(false);
    }
    // The floating branch is part of the pipeline: rebuild it (not while recording).
    if matches!(u.st.borrow().rec, Rec::Idle) {
        start_camera(u, None);
    }
}

/* ---------- mode ---------- */

fn update_mode_ui(u: &U) {
    let mode = u.st.borrow().prefs.mode;
    for (i, b) in u.mode_btns.iter().enumerate() {
        set_on(b, i == mode as usize);
    }
    if mode == Mode::Photo { u.shutter.add_css_class("photo") } else { u.shutter.remove_css_class("photo") }
    u.shutter.set_tooltip_text(Some(match mode {
        Mode::Video => "Grabar (espacio)",
        Mode::Photo => "Hacer foto (espacio)",
        Mode::Screen => "Grabar la pantalla (espacio). Super+G para parar",
    }));
    u.res_dd.set_visible(mode != Mode::Screen);
    if mode == Mode::Screen && u.st.borrow().player.is_none() {
        show_message(u, Some("Modo pantalla.\nPulsa grabar: la ventana se oculta y se graba la pantalla.\nSuper+G para parar."));
    }
}

fn set_mode(u: &U, mode: Mode) {
    if !matches!(u.st.borrow().rec, Rec::Idle) {
        return;
    }
    let prev = {
        let mut st = u.st.borrow_mut();
        let prev = st.prefs.mode;
        st.prefs.mode = mode;
        st.prefs.save();
        prev
    };
    show_message(u, None);
    update_mode_ui(u);
    // Screen mode has no preview: the camera only runs if it floats.
    if prev != mode && (prev == Mode::Screen || mode == Mode::Screen) {
        start_camera(u, None);
    }
}

/* ---------- wiring ---------- */

fn wire(u: &U, back_btn: gtk::Button, reveal_btn: gtk::Button, trash_btn: gtk::Button, folder_btn: gtk::Button, float_frame: gtk::Box) {
    macro_rules! on {
        ($w:expr, $sig:ident, |$u:ident| $body:expr) => {{
            let weak = Rc::downgrade(u);
            $w.$sig(move |_| {
                if let Some($u) = weak.upgrade() {
                    $body;
                }
            });
        }};
    }
    on!(u.shutter, connect_clicked, |u| shutter(&u));
    on!(u.mode_btns[0], connect_clicked, |u| set_mode(&u, Mode::Video));
    on!(u.mode_btns[1], connect_clicked, |u| set_mode(&u, Mode::Photo));
    on!(u.mode_btns[2], connect_clicked, |u| set_mode(&u, Mode::Screen));
    on!(u.mirror_btn, connect_clicked, |u| {
        let on = { let mut st = u.st.borrow_mut(); st.prefs.mirror = !st.prefs.mirror; st.prefs.save(); st.prefs.mirror };
        set_on(&u.mirror_btn, on);
        if let Some(c) = &u.st.borrow().cam { c.set_mirror(on) }
    });
    on!(u.count_btn, connect_clicked, |u| {
        let on = { let mut st = u.st.borrow_mut(); st.prefs.countdown = !st.prefs.countdown; st.prefs.save(); st.prefs.countdown };
        set_on(&u.count_btn, on);
    });
    on!(u.mic_btn, connect_clicked, |u| {
        let on = { let mut st = u.st.borrow_mut(); st.prefs.mic_on = !st.prefs.mic_on; st.prefs.save(); st.prefs.mic_on };
        set_on(&u.mic_btn, on);
        if on { u.meter.remove_css_class("muted") } else { u.meter.add_css_class("muted") }
        if let Some(c) = &u.st.borrow().cam { c.set_mic(on) }
    });
    on!(u.float_btn, connect_clicked, |u| cycle_float(&u));
    on!(u.cam_dd, connect_selected_notify, |u| {
        if !u.filling.get() {
            let i = u.cam_dd.selected() as usize;
            let path = u.st.borrow().cams.get(i).map(|c| c.path.clone());
            if let Some(p) = path { let mut st = u.st.borrow_mut(); st.prefs.cam = p; st.prefs.save(); }
            start_camera(&u, None);
        }
    });
    on!(u.mic_dd, connect_selected_notify, |u| {
        if !u.filling.get() {
            let i = u.mic_dd.selected() as usize;
            let name = u.st.borrow().mics.get(i).map(|m| m.name.clone());
            if let Some(n) = name { let mut st = u.st.borrow_mut(); st.prefs.mic = n; st.prefs.save(); }
            start_camera(&u, None);
        }
    });
    on!(u.res_dd, connect_selected_notify, |u| {
        if !u.filling.get() {
            { let mut st = u.st.borrow_mut(); st.prefs.res = if u.res_dd.selected() == 1 { 1080 } else { 720 }; st.prefs.save(); }
            start_camera(&u, None);
        }
    });
    on!(back_btn, connect_clicked, |u| show_live(&u));
    on!(u.play_btn, connect_clicked, |u| toggle_play(&u));
    on!(reveal_btn, connect_clicked, |u| { let n = u.st.borrow().selected.clone(); reveal(&u, n) });
    on!(trash_btn, connect_clicked, |u| trash_selected(&u));
    on!(folder_btn, connect_clicked, |u| reveal(&u, None));

    {
        let weak = Rc::downgrade(u);
        u.seek.connect_change_value(move |_, _, v| {
            if let Some(u) = weak.upgrade() {
                if let Some(p) = &u.st.borrow().player {
                    if let Some(d) = p.playbin.query_duration::<gst::ClockTime>() {
                        let t = gst::ClockTime::from_nseconds((d.nseconds() as f64 * v.clamp(0.0, 1.0)) as u64);
                        let _ = p.playbin.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, t);
                    }
                }
            }
            glib::Propagation::Proceed
        });
    }

    // Keyboard
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let weak = Rc::downgrade(u);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(u) = weak.upgrade() else { return glib::Propagation::Proceed };
            if mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK) {
                return glib::Propagation::Proceed;
            }
            let playing_video = u.st.borrow().player.is_some();
            match key {
                gdk::Key::space => {
                    if playing_video { toggle_play(&u) } else { shutter(&u) }
                }
                gdk::Key::Escape => show_live(&u),
                gdk::Key::e | gdk::Key::E => u.mirror_btn.emit_clicked(),
                gdk::Key::t | gdk::Key::T => u.count_btn.emit_clicked(),
                gdk::Key::m | gdk::Key::M => u.mic_btn.emit_clicked(),
                gdk::Key::c | gdk::Key::C => u.float_btn.emit_clicked(),
                gdk::Key::a | gdk::Key::A => {
                    if u.cam_set_btn.is_sensitive() {
                        u.cam_set_btn.popup()
                    }
                }
                gdk::Key::f | gdk::Key::F => {
                    let next = match u.st.borrow().prefs.mode { Mode::Video => Mode::Photo, Mode::Photo => Mode::Screen, Mode::Screen => Mode::Video };
                    set_mode(&u, next);
                }
                gdk::Key::p | gdk::Key::P => set_mode(&u, Mode::Screen),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
    }
    u.window.add_controller(keys);

    // Closing: finish a recording first, then quit (the floating window goes too).
    {
        let weak = Rc::downgrade(u);
        u.window.connect_close_request(move |_| {
            let Some(u) = weak.upgrade() else { return glib::Propagation::Proceed };
            let recording = !matches!(u.st.borrow().rec, Rec::Idle);
            if recording {
                u.st.borrow_mut().quit_after_save = true;
                stop_recording(&u);
                u.window.set_visible(false);
                return glib::Propagation::Stop;
            }
            stop_player(&u);
            stop_camera(&u);
            u.app.quit();
            glib::Propagation::Proceed
        });
    }

    // Floating camera: drag to move, wheel or double click to resize.
    let drag = gtk::GestureDrag::new();
    {
        let weak = Rc::downgrade(u);
        drag.connect_drag_update(move |_, dx, dy| {
            if let Some(u) = weak.upgrade() {
                // The surface follows the pointer, so each update is the delta since the last move.
                {
                    let mut st = u.st.borrow_mut();
                    st.prefs.float_x += dx as i32;
                    st.prefs.float_y += dy as i32;
                }
                place_float(&u);
            }
        });
    }
    {
        let weak = Rc::downgrade(u);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(u) = weak.upgrade() {
                u.st.borrow().prefs.save();
            }
        });
    }
    float_frame.add_controller(drag);
    let resize = move |u: &U, step: i32| {
        {
            let mut st = u.st.borrow_mut();
            st.prefs.float_size = (st.prefs.float_size as i32 + step).rem_euclid(3) as usize;
            st.prefs.save();
        }
        place_float(u);
    };
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    {
        let weak = Rc::downgrade(u);
        scroll.connect_scroll(move |_, _, dy| {
            if let Some(u) = weak.upgrade() {
                let cur = u.st.borrow().prefs.float_size as i32;
                let next = (cur + if dy > 0.0 { -1 } else { 1 }).clamp(0, 2);
                if next != cur {
                    resize(&u, next - cur);
                }
            }
            glib::Propagation::Stop
        });
    }
    float_frame.add_controller(scroll);
    let click = gtk::GestureClick::new();
    {
        let weak = Rc::downgrade(u);
        click.connect_pressed(move |_, n, _, _| {
            if n == 2 {
                if let Some(u) = weak.upgrade() {
                    resize(&u, 1);
                }
            }
        });
    }
    float_frame.add_controller(click);

    // Theme follows the system (darkman).
    if let Some(s) = gtk::Settings::default() {
        let weak = Rc::downgrade(u);
        s.connect_gtk_interface_color_scheme_notify(move |_| {
            if let Some(u) = weak.upgrade() {
                apply_theme(&u);
            }
        });
    }
}

/* ---------- main ---------- */

fn main() -> glib::ExitCode {
    if let Err(e) = gst::init() {
        eprintln!("GStreamer: {e}");
        return glib::ExitCode::FAILURE;
    }
    let app = gtk::Application::builder().application_id(APP_ID).build();
    let ui: Rc<RefCell<Option<U>>> = Rc::new(RefCell::new(None));
    app.connect_activate(move |app| {
        // A second launch (Super+G): stop a screen recording, or bring the window up.
        if let Some(u) = ui.borrow().as_ref() {
            if matches!(u.st.borrow().rec, Rec::Screen { .. }) {
                stop_recording(u);
            } else {
                u.window.set_visible(true);
                u.window.present();
            }
            return;
        }
        let css = gtk::CssProvider::new();
        css.load_from_string(include_str!("style.css"));
        gtk::style_context_add_provider_for_display(&gdk::Display::default().unwrap(), &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

        let u = build(app);
        apply_theme(&u);
        {
            let st = u.st.borrow();
            set_on(&u.mirror_btn, st.prefs.mirror);
            set_on(&u.count_btn, st.prefs.countdown);
            set_on(&u.mic_btn, st.prefs.mic_on);
            if !st.prefs.mic_on {
                u.meter.add_css_class("muted");
            }
        }
        update_mode_ui(&u);
        float_ui(&u);
        u.window.present();
        fill_devices(&u);
        if u.st.borrow().prefs.float_on {
            place_float(&u);
            u.float_win.set_visible(true);
        }
        if !start_camera(&u, None) || u.st.borrow().cam.is_none() {
            apply_cam_settings(&u);
        }
        refresh(&u);
        *ui.borrow_mut() = Some(u);
    });
    app.run()
}
