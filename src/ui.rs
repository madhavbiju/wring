use crate::adb::{Phone, RemoteFile};
use crate::ffmpeg::Encoder;
use crate::pipeline::{self, Encoded, Msg, Run, Stage};
use crate::store::{self, Journal, MaxRes, PRESET_FOLDERS, Quality, Settings};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariant, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const REPO_URL: Option<&str> = Some(env!("CARGO_PKG_REPOSITORY"));

/// One option of a segmented control: solid accent when chosen, outlined otherwise.
fn segment(label: &'static str, on: bool) -> Button {
    // aria_selected, not selected(): a selected primary button paints the darker "pressed" shade.
    let b = Button::new(label).label(label).aria_selected(on);
    if on { b.primary() } else { b.outline() }
}

pub fn fmt_size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 { format!("{:.2} GB", b / 1e9) } else { format!("{:.1} MB", b / 1e6) }
}

struct Row {
    file: RemoteFile,
    selected: bool,
    stage: Stage,
    progress: f32,
    /// Handled this session (or earlier), so "Compress" leaves it alone even while it stays ticked.
    finished: bool,
    /// Compressed copy on this computer, and our copy of the original.
    output: Option<PathBuf>,
    local: Option<PathBuf>,
}

impl Row {
    /// Compressed here but the phone still has the original.
    fn awaiting_replace(&self) -> bool {
        matches!(self.stage, Stage::Done { on_phone: false, .. }) && self.output.is_some()
    }
}

pub struct MainView {
    settings: Settings,
    journal: Arc<Mutex<Journal>>,
    phone: Option<Arc<Phone>>,
    status: SharedString,
    free: Option<u64>,
    encoder: Option<Encoder>,
    rows: Vec<Row>,
    busy: bool,
    /// From "Find video folders": (folder, videos, bytes).
    discovered: Vec<(String, usize, u64)>,
    finding: bool,
    /// Folder choice changed since the last scan, so the list was cleared.
    stale: bool,
    pending_run: Option<Run>,
    logo: Arc<Image>,
    /// (tool, version) for the About dialog; filled in the background at startup.
    versions: Vec<(&'static str, Option<String>)>,
    logo_on_light: Arc<Image>,
    running: bool,
    cancel: Arc<AtomicBool>,
    custom: Entity<InputState>,
    _appearance: Subscription,
    _custom_changed: Subscription,
}

impl MainView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings: Settings = store::load(&store::settings_path());
        let custom = cx.new(|cx| {
            InputState::new(window, cx).placeholder("/sdcard/Other/folder").default_value(settings.custom_folder.clone())
        });
        let custom_changed = cx.subscribe(&custom, |this: &mut Self, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) && input.read(cx).value().trim() != this.settings.custom_folder {
                this.folders_changed(cx);
            }
        });
        cx.spawn(async move |this, cx| {
            let (enc, versions) = cx
                .background_executor()
                .spawn(async {
                    let v = ["ffmpeg", "ffprobe", "adb"].map(|t| (t, crate::ffmpeg::tool_version(t))).to_vec();
                    (Encoder::detect(), v)
                })
                .await;
            this.update(cx, |this, cx| {
                this.encoder = enc;
                this.versions = versions;
                cx.notify();
            })
            .ok();
        })
        .detach();
        let mut view = Self {
            settings,
            journal: Arc::new(Mutex::new(store::load(&store::journal_path()))),
            phone: None,
            status: "Looking for your phone…".into(),
            free: None,
            encoder: None,
            rows: vec![],
            busy: false,
            discovered: vec![],
            finding: false,
            stale: false,
            pending_run: None,
            versions: vec![],
            logo: Arc::new(Image::from_bytes(ImageFormat::Png, include_bytes!("../assets/logo.png").to_vec())),
            logo_on_light: Arc::new(Image::from_bytes(ImageFormat::Png, include_bytes!("../assets/logo-on-light.png").to_vec())),
            running: false,
            cancel: Arc::default(),
            custom,
            _appearance: cx.observe_window_appearance(window, |this, window, cx| this.apply_theme(window, cx)),
            _custom_changed: custom_changed,
        };
        view.apply_theme(window, cx);
        view.connect(cx);
        view
    }

    /// `settings.dark == None` follows the OS appearance.
    fn apply_theme(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.settings.dark {
            None => Theme::sync_system_appearance(Some(window), cx),
            Some(d) => Theme::change(if d { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx),
        }
        // The icon's coral orange (also ACCENT in scripts/build-icon.py), in both modes. Theme::update also syncs the
        // token copy that checkboxes, switches and buttons actually paint with.
        Theme::update(cx, |t| {
            let (orange, hover, active): (Hsla, Hsla, Hsla) = (rgb(0xF26B3A).into(), rgb(0xF5845A).into(), rgb(0xD9552A).into());
            let white: Hsla = rgb(0xFFFFFF).into();
            let c = &mut **t; // ThemeColor, so fields borrow separately
            for f in [&mut c.primary, &mut c.button_primary, &mut c.ring, &mut c.progress_bar, &mut c.caret, &mut c.slider_bar, &mut c.slider_thumb, &mut c.list_active_border] {
                *f = orange;
            }
            c.primary_hover = hover;
            c.button_primary_hover = hover;
            c.primary_active = active;
            c.button_primary_active = active;
            c.primary_foreground = white;
            c.button_primary_foreground = white;
            c.selection = orange.opacity(0.3);
            c.list_active = orange.opacity(0.12);
        });
        window.refresh();
    }

    /// The listed videos no longer match the chosen folders; make the user rescan.
    fn folders_changed(&mut self, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            self.rows.clear();
            self.stale = true;
            cx.notify();
        }
    }

    fn save_settings(&self) {
        let _ = store::save(&store::settings_path(), &self.settings);
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        self.busy = true;
        cx.spawn(async move |this, cx| {
            let r = cx
                .background_executor()
                .spawn(async { Phone::connect().map(|p| { let free = p.free_bytes(); (Arc::new(p), free) }) })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match r {
                    Ok((p, free)) => {
                        this.status = format!("{} ({})", p.model, p.serial).into();
                        this.free = free;
                        this.phone = Some(p);
                    }
                    Err(e) => {
                        this.status = e.to_string().into();
                        this.phone = None;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn find_folders(&mut self, cx: &mut Context<Self>) {
        let Some(phone) = self.phone.clone() else { return };
        self.finding = true;
        cx.spawn(async move |this, cx| {
            let r = cx.background_executor().spawn(async move { phone.video_folders() }).await;
            this.update(cx, |this, cx| {
                this.finding = false;
                match r {
                    Ok(d) => this.discovered = d,
                    Err(e) => this.status = format!("Folder search failed: {e}").into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn scan(&mut self, cx: &mut Context<Self>) {
        let Some(phone) = self.phone.clone() else { return };
        self.settings.custom_folder = self.custom.read(cx).value().trim().to_string();
        self.save_settings();
        let mut dirs = self.settings.folders.clone();
        if !self.settings.custom_folder.is_empty() {
            dirs.push(self.settings.custom_folder.clone());
        }
        self.busy = true;
        cx.spawn(async move |this, cx| {
            let r = cx.background_executor().spawn(async move { phone.scan(&dirs) }).await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match r {
                    Ok(mut files) => {
                        this.stale = false;
                        files.sort_by(|a, b| b.mtime.cmp(&a.mtime));
                        let j = this.journal.lock().unwrap();
                        let work = this.settings.work_dir.clone();
                        this.rows = files
                            .into_iter()
                            .map(|file| {
                                let done = j.is_done(&file.path, file.size, file.mtime);
                                // A compressed copy from an earlier session that never went back to the phone.
                                let out = pipeline::output_path(&work, &file.path);
                                let pending = std::fs::metadata(&out).ok().map(|m| m.len()).filter(|n| done && *n != file.size);
                                Row {
                                    selected: !done,
                                    stage: match pending {
                                        Some(new_size) => Stage::Done { new_size, on_phone: false },
                                        None if done => Stage::Skipped("done earlier"),
                                        None => Stage::Queued,
                                    },
                                    progress: 0.0,
                                    finished: done,
                                    output: pending.map(|_| out),
                                    local: Some(pipeline::original_path(&work, &file.path)),
                                    file,
                                }
                            })
                            .collect();
                    }
                    Err(e) => this.status = format!("Scan failed: {e}").into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn confirm(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        title: String,
        body: String,
        ok: &'static str,
        then: fn(&mut Self, &mut Context<Self>),
    ) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            alert
                .title(title.clone())
                .description(body.clone())
                .ok_text(ok)
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    view.update(cx, |this, cx| then(this, cx)).ok();
                    true
                })
        });
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.replace_on_phone && !self.settings.keep_originals {
            self.confirm(
                window,
                cx,
                "Delete originals for good?".into(),
                "Originals on your phone will be replaced and no copy will be kept on this computer. This can't be undone.".into(),
                "Replace them",
                Self::run,
            );
        } else {
            self.run(cx);
        }
    }

    fn start_replace_later(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.rows.iter().filter(|r| r.selected && r.awaiting_replace()).count();
        let backup = if self.settings.keep_originals {
            "Your originals stay in the work folder on this computer."
        } else {
            "No copy of the originals will be kept on this computer. This can't be undone."
        };
        self.confirm(
            window,
            cx,
            format!("Replace {n} video{} on your phone?", if n == 1 { "" } else { "s" }),
            format!("Each original on the phone is swapped for its compressed version. {backup}"),
            "Replace on phone",
            Self::replace_later,
        );
    }

    fn replace_later(&mut self, cx: &mut Context<Self>) {
        let Some(phone) = self.phone.clone() else { return };
        let items: Vec<Encoded> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.selected && r.awaiting_replace())
            .map(|(id, r)| Encoded {
                id,
                file: r.file.clone(),
                local: r.local.clone().unwrap_or_default(),
                out: r.output.clone().unwrap(),
                new_size: 0,
            })
            .collect();
        let Some(encoder) = self.encoder else { return };
        let rx = self.begin(phone, encoder, cx);
        let run = self.pending_run.take().unwrap();
        std::thread::spawn(move || run.replace_later(items));
        self.listen(rx, cx);
    }

    fn show_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut rows: Vec<(&'static str, String)> = vec![
            ("Version", env!("CARGO_PKG_VERSION").to_string()),
            ("Author", env!("CARGO_PKG_AUTHORS").replace(':', ", ")),
            ("Source code", REPO_URL.map_or("GitHub link coming soon".into(), |u| u.trim_start_matches("https://").to_string())),
        ];
        for (tool, v) in &self.versions {
            rows.push((tool, v.clone().unwrap_or_else(|| "not found".into())));
        }
        rows.push(("Encoder", self.encoder.map_or("none detected".into(), |e| e.label().to_string())));
        rows.push(("Platform", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)));
        let logo = if cx.theme().is_dark() { self.logo.clone() } else { self.logo_on_light.clone() };
        window.open_dialog(cx, move |dialog, _, cx| {
            let t = cx.theme();
            let table = rows.iter().map(|(k, v)| {
                let link = (*k == "Source code").then_some(REPO_URL).flatten();
                h_flex()
                    .justify_between()
                    .gap_4()
                    .py_1()
                    .border_b_1()
                    .border_color(t.border)
                    .child(div().text_sm().text_color(t.muted_foreground).child(*k))
                    .child(match link {
                        Some(url) => Button::new("repo").label(v.clone()).link().small().on_click(move |_, _, cx| cx.open_url(url)).into_any_element(),
                        None => div().text_sm().child(v.clone()).into_any_element(),
                    })
            });
            dialog.w(px(420.)).child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .pb_2()
                    .child(img(logo.clone()).w(px(92.)).h(px(45.)))
                    .child(div().text_xl().font_weight(FontWeight::BOLD).child("Wring"))
                    .child(div().w_full().text_center().text_sm().text_color(t.muted_foreground).child(env!("CARGO_PKG_DESCRIPTION")))
                    .child(v_flex().w_full().mt_3().children(table))
                    .child(
                        div()
                            .mt_2()
                            .w_full()
                            .text_center()
                            .text_xs()
                            .text_color(t.muted_foreground)
                            .child("Video processing by FFmpeg (ffmpeg.org), run as a separate program under its own license."),
                    ),
            )
        });
    }

    fn open_output(&mut self, cx: &mut Context<Self>) {
        let dir = self.settings.work_dir.join("compressed");
        let _ = std::fs::create_dir_all(&dir);
        cx.open_with_system(&dir);
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        let (Some(phone), Some(encoder)) = (self.phone.clone(), self.encoder) else { return };
        let jobs: Vec<(usize, RemoteFile)> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.selected && !r.finished)
            .map(|(i, r)| (i, r.file.clone()))
            .collect();
        if jobs.is_empty() {
            return;
        }
        for (i, _) in &jobs {
            self.rows[*i].stage = Stage::Queued;
            self.rows[*i].progress = 0.0;
        }
        let rx = self.begin(phone, encoder, cx);
        let run = self.pending_run.take().unwrap();
        std::thread::spawn(move || run.run(jobs));
        self.listen(rx, cx);
    }

    /// Shared setup for a background run; the Run waits in `pending_run` for the caller to start it.
    fn begin(&mut self, phone: Arc<Phone>, encoder: Encoder, cx: &mut Context<Self>) -> smol::channel::Receiver<Msg> {
        let _ = std::fs::create_dir_all(&self.settings.work_dir);
        self.cancel.store(false, Ordering::Relaxed);
        self.running = true;
        let (tx, rx) = smol::channel::unbounded();
        self.pending_run = Some(Run {
            phone,
            settings: self.settings.clone(),
            encoder,
            cancel: self.cancel.clone(),
            journal: self.journal.clone(),
            tx,
        });
        cx.notify();
        rx
    }

    fn listen(&mut self, rx: smol::channel::Receiver<Msg>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                let done = matches!(msg, Msg::Finished);
                let alive = this.update(cx, |this, cx| {
                    match msg {
                        Msg::Update { id, stage, progress } => {
                            let row = &mut this.rows[id];
                            // Failed/canceled rows stay eligible for another try.
                            row.finished = matches!(stage, Stage::Done { .. } | Stage::Kept(_) | Stage::Skipped(_));
                            row.stage = stage;
                            row.progress = progress;
                        }
                        Msg::Compressed { id, out, local } => {
                            this.rows[id].output = Some(out);
                            this.rows[id].local = Some(local);
                        }
                        Msg::Finished => {
                            this.running = false;
                            // Rows still waiting in the queue were never touched; leave them as they were.
                            for r in this.rows.iter_mut().filter(|r| matches!(r.stage, Stage::Pulling | Stage::Encoding | Stage::Uploading)) {
                                r.stage = Stage::Canceled;
                            }
                            this.free = this.phone.as_ref().and_then(|p| p.free_bytes());
                        }
                    }
                    cx.notify();
                });
                if done || alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn pick_work_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Use this folder".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = rx.await
                && let Some(p) = paths.pop()
            {
                this.update(cx, |this, cx| {
                    this.settings.work_dir = p;
                    this.save_settings();
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn set<F: Fn(&mut Settings) + 'static>(&self, cx: &mut Context<Self>, f: F) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _: &bool, _, cx| {
            f(&mut this.settings);
            this.save_settings();
            cx.notify();
        })
    }

    fn settings_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.settings;
        let locked = self.running;
        let heading = |t: &'static str| div().text_base().font_weight(FontWeight::SEMIBOLD).child(t);
        let section = |title: &'static str| v_flex().gap_2().child(heading(title));
        let muted = cx.theme().muted_foreground;

        // Presets, then found folders, then anything picked earlier that neither list has.
        let mut list: Vec<(String, Option<(usize, u64)>)> = PRESET_FOLDERS.iter().map(|f| (f.to_string(), None)).collect();
        for (d, n, b) in &self.discovered {
            match list.iter_mut().find(|(f, _)| f == d) {
                Some(e) => e.1 = Some((*n, *b)),
                None => list.push((d.clone(), Some((*n, *b)))),
            }
        }
        for f in &s.folders {
            if !list.iter().any(|(x, _)| x == f) {
                list.push((f.clone(), None));
            }
        }
        let folders = list.into_iter().enumerate().map(|(i, (f, stats))| {
            let mut label = f.trim_start_matches("/sdcard/").to_string();
            if let Some((n, b)) = stats {
                label = format!("{label}  ·  {n} · {}", fmt_size(b));
            }
            Checkbox::new(("folder", i))
                .label(label)
                .checked(s.folders.contains(&f))
                .disabled(locked)
                .on_click(cx.listener(move |this, _: &bool, _, cx| {
                    let s = &mut this.settings;
                    if let Some(i) = s.folders.iter().position(|x| *x == f) {
                        s.folders.remove(i);
                    } else {
                        s.folders.push(f.clone());
                    }
                    this.save_settings();
                    this.folders_changed(cx);
                }))
        }).collect::<Vec<_>>();

        let quality = ButtonGroup::new("quality")
            .small()
            .disabled(locked)
            .children([("Best", Quality::Better), ("Balanced", Quality::Balanced), ("Smaller", Quality::Smaller)].map(
                |(l, q)| segment(l, s.quality == q),
            ))
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                if let Some(&i) = clicks.first() {
                    this.settings.quality = [Quality::Better, Quality::Balanced, Quality::Smaller][i];
                    this.save_settings();
                    cx.notify();
                }
            }));

        let res = ButtonGroup::new("res")
            .small()
            .disabled(locked)
            .children([("Original", MaxRes::Original), ("1080p", MaxRes::P1080), ("720p", MaxRes::P720)].map(
                |(l, r)| segment(l, s.max_res == r),
            ))
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                if let Some(&i) = clicks.first() {
                    this.settings.max_res = [MaxRes::Original, MaxRes::P1080, MaxRes::P720][i];
                    this.save_settings();
                    cx.notify();
                }
            }));

        let folders_title = h_flex().justify_between().items_center().child(heading("Folders on phone")).child(
            Button::new("find")
                .label("Find all")
                .ghost()
                .small()
                .tooltip("Search the whole phone for folders with videos")
                .disabled(self.phone.is_none() || self.finding || locked)
                .loading(self.finding)
                .on_click(cx.listener(|this, _, _, cx| this.find_folders(cx))),
        );

        v_flex()
            .id("settings")
            .size_full()
            .overflow_y_scrollbar()
            .p_4()
            .gap_6()
            .child(
                v_flex()
                    .gap_2()
                    .child(folders_title)
                    .children(folders)
                    .child(Input::new(&self.custom).small().disabled(locked))
                    .child(
                        Button::new("scan")
                            .label("Scan selected folders")
                            .primary()
                            .disabled(self.phone.is_none() || self.busy || locked)
                            .loading(self.busy && self.phone.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.scan(cx))),
                    ),
            )
            .child(section("Quality").child(quality))
            .child(section("Max resolution").child(res))
            .child(
                section("After compressing")
                    .child(
                        Switch::new("replace")
                            .label("Replace videos on phone")
                            .checked(s.replace_on_phone)
                            .disabled(locked)
                            .on_click(self.set(cx, |s| s.replace_on_phone = !s.replace_on_phone)),
                    )
                    .child(
                        Switch::new("keep")
                            .label("Keep originals on this computer")
                            .checked(s.keep_originals)
                            .disabled(locked)
                            .on_click(self.set(cx, |s| s.keep_originals = !s.keep_originals)),
                    ),
            )
            .child(
                section("Work folder")
                    .child(div().text_xs().text_color(muted).child(s.work_dir.display().to_string()))
                    .child(
                        Button::new("workdir")
                            .label("Change…")
                            .small()
                            .disabled(locked)
                            .on_click(cx.listener(|this, _, _, cx| this.pick_work_dir(cx))),
                    ),
            )
            .child(section("Encoder").child(div().text_xs().text_color(muted).child(match self.encoder {
                Some(e) => e.label().to_string(),
                None => "Detecting… (needs ffmpeg)".into(),
            })))
            // Scroll containers drop bottom padding; this keeps the same gap at the end as at the top.
            .child(div().flex_none().h_1())
    }

    fn list_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let n = self.rows.iter().filter(|r| r.selected).count();
        let all = n == self.rows.len();
        h_flex()
            .flex_none()
            .px_4()
            .py_2()
            .gap_3()
            .bg(t.list_head)
            .border_b_1()
            .border_color(t.border)
            .child(
                Checkbox::new("select-all")
                    .label(if all { "Deselect all" } else { "Select all" })
                    .checked(n > 0)
                    .indeterminate(n > 0 && !all)
                    .disabled(self.running)
                    .on_click(cx.listener(move |this, _: &bool, _, cx| {
                        for r in &mut this.rows {
                            r.selected = !all;
                        }
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(div().text_xs().text_color(t.muted_foreground).child(format!("{} videos", self.rows.len())))
    }

    fn row(&self, i: usize, r: &Row, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let (text, color) = match &r.stage {
            Stage::Queued => (String::new(), t.muted_foreground),
            Stage::Pulling => ("Downloading".into(), t.info),
            Stage::Encoding => ("Compressing".into(), t.info),
            Stage::Uploading => ("Uploading".into(), t.info),
            Stage::Done { new_size, on_phone } => (
                format!(
                    "{} → {} (−{:.0}%){}",
                    fmt_size(r.file.size),
                    fmt_size(*new_size),
                    100.0 * (1.0 - *new_size as f64 / r.file.size.max(1) as f64),
                    if *on_phone { " · on phone" } else { "" }
                ),
                t.success,
            ),
            Stage::Kept(why) | Stage::Skipped(why) => (format!("Skipped: {why}"), t.muted_foreground),
            Stage::Failed(e) => (format!("Failed: {e}"), t.danger),
            Stage::Canceled => ("Canceled".into(), t.muted_foreground),
        };
        let active = matches!(r.stage, Stage::Pulling | Stage::Encoding | Stage::Uploading);
        let output = r.output.clone().filter(|_| !self.running && matches!(r.stage, Stage::Done { .. }));
        h_flex()
            .id(("row", i))
            .when_some(output, |d, out| {
                d.cursor_pointer()
                    .hover(|s| s.bg(t.list_hover))
                    .tooltip(|window, cx| Tooltip::new("Open compressed video").build(window, cx))
                    .on_click(move |_, _, cx| cx.open_with_system(&out))
            })
            .px_4()
            .py_1p5()
            .gap_3()
            .border_b_1()
            .border_color(t.border)
            .child(
                Checkbox::new(("sel", i))
                    .checked(r.selected)
                    .disabled(self.running)
                    .on_click(cx.listener(move |this, v: &bool, _, cx| {
                        this.rows[i].selected = *v;
                        cx.notify();
                    })),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().text_ellipsis().child(r.file.name().to_string()))
                    .child(div().text_xs().text_color(t.muted_foreground).text_ellipsis().child(r.file.path.clone())),
            )
            .child(div().w(px(80.)).text_sm().text_right().child(fmt_size(r.file.size)))
            .child(
                v_flex()
                    .w(px(260.))
                    .gap_1()
                    .child(div().text_xs().text_color(color).text_ellipsis().child(text))
                    .when(active, |d| d.child(Progress::new(("p", i)).value(r.progress * 100.0))),
            )
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let selected: Vec<&Row> = self.rows.iter().filter(|r| r.selected).collect();
        let sel_bytes: u64 = selected.iter().map(|r| r.file.size).sum();
        let saved: i64 = self
            .rows
            .iter()
            .filter_map(|r| match r.stage {
                Stage::Done { new_size, .. } => Some(r.file.size as i64 - new_size as i64),
                _ => None,
            })
            .sum();
        let in_run: Vec<&Row> = self.rows.iter().filter(|r| r.selected).collect();
        let overall = if self.running && !in_run.is_empty() {
            in_run.iter().filter(|r| r.stage.is_final()).count() as f32 / in_run.len() as f32 * 100.0
        } else {
            0.0
        };
        let rows: Vec<AnyElement> = self.rows.iter().enumerate().map(|(i, r)| self.row(i, r, cx).into_any_element()).collect();
        let n_todo = selected.iter().filter(|r| !r.finished).count();
        let n_replace = selected.iter().filter(|r| r.awaiting_replace()).count();

        v_flex()
            .size_full()
            .bg(t.background)
            .text_color(t.foreground)
            .child(
                h_flex()
                    .flex_none()
                    .bg(t.background)
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(t.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            // logo.png is 618×301
                            .child(img(if t.is_dark() { self.logo.clone() } else { self.logo_on_light.clone() }).h(px(22.)).w(px(45.))),
                    )
                    .child(div().flex_none().w(px(1.)).h(px(20.)).bg(t.border))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(div().flex_none().size(px(8.)).rounded_full().bg(if self.phone.is_some() { t.success } else { t.warning }))
                            .child(div().min_w_0().text_sm().text_ellipsis().text_color(t.muted_foreground).child(self.status.clone())),
                    )
                    .when_some(self.free, |d, f| d.child(div().text_sm().text_color(t.muted_foreground).child(format!("{} free", fmt_size(f)))))
                    .child(
                        Button::new("about")
                            .label("About")
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| this.show_about(window, cx))),
                    )
                    .child(
                        Button::new("theme")
                            .label(if t.is_dark() { "Light mode" } else { "Dark mode" })
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.settings.dark = Some(!cx.theme().is_dark());
                                this.save_settings();
                                this.apply_theme(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("reconnect")
                            .label("Reconnect")
                            .small()
                            .disabled(self.busy || self.running)
                            .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        h_resizable("main")
                            .child(resizable_panel().size(px(320.)).size_range(px(260.)..px(600.)).fixed().child(self.settings_panel(cx)))
                            .child(resizable_panel().child(
                        v_flex().size_full().min_h_0().min_w_0().child(if rows.is_empty() {
                            div()
                                .id("empty")
                                .flex_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(t.muted_foreground)
                                .child(if self.stale {
                                    "Folders changed. Press Scan selected folders to list their videos."
                                } else {
                                    "Connect your phone and press Scan to find videos."
                                })
                                .into_any_element()
                        } else {
                            v_flex()
                                .size_full()
                                .child(self.list_header(cx))
                                .child(div().id("rows").flex_1().min_h_0().overflow_y_scrollbar().children(rows))
                                .into_any_element()
                        }),
                            )),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .bg(t.background)
                    .px_4()
                    .py_3()
                    .gap_4()
                    .border_t_1()
                    .border_color(t.border)
                    .child(div().text_sm().child(format!("{} selected · {}", selected.len(), fmt_size(sel_bytes))))
                    .when(saved > 0, |d| d.child(div().text_sm().text_color(t.success).child(format!("Saved {}", fmt_size(saved as u64)))))
                    .child(div().flex_1().when(self.running, |d| d.child(Progress::new("overall").value(overall))))
                    .child(
                        Button::new("open-output")
                            .label("Open output folder")
                            .on_click(cx.listener(|this, _, _, cx| this.open_output(cx))),
                    )
                    .when(!self.running && n_replace > 0 && !self.settings.replace_on_phone, |d| {
                        d.child(
                            Button::new("replace-later")
                                .label(format!("Replace {n_replace} on phone"))
                                .warning()
                                .disabled(self.phone.is_none())
                                .on_click(cx.listener(|this, _, window, cx| this.start_replace_later(window, cx))),
                        )
                    })
                    .child(if self.running {
                        Button::new("cancel")
                            .label("Cancel")
                            .danger()
                            .disabled(self.cancel.load(Ordering::Relaxed))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel.store(true, Ordering::Relaxed);
                                cx.notify();
                            }))
                    } else {
                        Button::new("start")
                            .label(if self.settings.replace_on_phone { "Compress & replace on phone" } else { "Compress" })
                            .primary()
                            .disabled(n_todo == 0 || self.phone.is_none() || self.encoder.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                    }),
            )
    }
}
