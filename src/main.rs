//! Jhon: menu bar voice assistant. Click the icon, press Mulai, speak, press Berhenti, Jhon does it.

mod brain;
mod hear;
mod mac;
mod memory;
mod remind;

use block2::RcBlock;
use brain::Run;
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use hear::Mic;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
    sel,
};
use objc2_app_kit::*;
use objc2_avf_audio::{AVAudioApplication, AVAudioApplicationRecordPermission};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSEdgeInsets, NSObject, NSObjectProtocol, NSString, NSTimer, NSUserDefaults, ns_string,
};
use objc2_user_notifications::{
    UNNotification, UNNotificationPresentationOptions, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::{
    cell::RefCell,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{Mutex, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

const W: f64 = 340.0;
/// Width of the text inside the popup.
const TEXT_W: f64 = W - 32.0;
/// Steps shown at once. A longer plan scrolls along with the current step.
const ROWS: usize = 8;
/// A forgotten microphone closes itself, without running anything.
const FORGOTTEN: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    Idle,
    Ready,
    Listening,
    Finishing,
    Working,
    Confirm,
    /// Paused until the user does something.
    Waiting,
    Done,
    Failed,
    Reminder,
}

/// Shared between the UI, the speech callback and the agent thread.
pub struct State {
    phase: Phase,
    heard: String,
    detail: String,
    /// The plan, and the index of the step being worked on.
    pub steps: Vec<String>,
    pub step: usize,
    since: Option<Instant>,
    /// Counts recordings, so the text of a cancelled one is ignored.
    session: u32,
    /// What Whisper made of the last recording.
    text: Option<Result<String, String>>,
    /// Microphone level and time, for the popup.
    meter: String,
}

impl State {
    const fn new() -> Self {
        State {
            phase: Phase::Idle,
            heard: String::new(),
            detail: String::new(),
            steps: Vec::new(),
            step: 0,
            since: None,
            session: 0,
            text: None,
            meter: String::new(),
        }
    }

    /// Forgets the previous command.
    fn clear(&mut self) {
        self.heard.clear();
        self.steps.clear();
        self.step = 0;
    }

    pub fn set(&mut self, phase: Phase, detail: String) {
        if self.phase != phase || self.detail != detail {
            (self.phase, self.detail, self.since) = (phase, detail, Some(Instant::now()));
        }
    }
}

pub static STATE: Mutex<State> = Mutex::new(State::new());

struct Ui {
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    panel: Retained<NSPanel>,
    title: Retained<NSTextField>,
    heard: Retained<NSTextField>,
    steps: Vec<Retained<NSTextField>>,
    detail: Retained<NSTextField>,
    /// Red box with what the user has to do.
    hint: Retained<NSStackView>,
    hint_text: Retained<NSTextField>,
    stack: Retained<NSStackView>,
    close: Retained<NSButton>,
    main: Retained<NSButton>,
}

#[derive(Default)]
struct Ivars {
    ui: RefCell<Option<Ui>>,
    mic: RefCell<Option<Mic>>,
    run: RefCell<Run>,
    timer: RefCell<Option<Retained<NSTimer>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}
    unsafe impl NSApplicationDelegate for Controller {}

    unsafe impl UNUserNotificationCenterDelegate for Controller {
        /// Without this macOS hides reminders while Jhon itself is the active app.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _n: &UNNotification,
            done: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            done.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }
    }

    impl Controller {
        #[unsafe(method(checkReminders:))]
        fn check_reminders(&self, _s: Option<&AnyObject>) {
            // The answer arrives on another thread, so a popup shows up on the next round.
            remind::check();
            self.render();
        }

        #[unsafe(method(clicked:))]
        fn clicked(&self, _s: Option<&AnyObject>) {
            let app = NSApplication::sharedApplication(self.mtm());
            if app.currentEvent().is_some_and(|e| e.r#type() == NSEventType::RightMouseUp) {
                let ui = self.ivars().ui.borrow();
                let Some(ui) = ui.as_ref() else { return };
                ui.item.setMenu(Some(&ui.menu));
                if let Some(b) = ui.item.button(self.mtm()) {
                    unsafe { b.performClick(None) };
                }
                ui.item.setMenu(None);
            } else {
                let phase = STATE.lock().unwrap().phase;
                // A stray click must not throw away a running task. Only Batal does.
                if matches!(phase, Phase::Working | Phase::Confirm | Phase::Waiting) {
                } else if phase == Phase::Idle {
                    let mut s = STATE.lock().unwrap();
                    s.clear();
                    s.set(Phase::Ready, "Klik Mulai, lalu ucapkan perintah.".into());
                    drop(s);
                    self.render();
                } else {
                    self.stop_now();
                }
            }
        }

        /// Option+Space: start, then finish and run. While Jhon works it cancels.
        #[unsafe(method(hotkey:))]
        fn hotkey(&self, _s: Option<&AnyObject>) {
            let phase = STATE.lock().unwrap().phase;
            match phase {
                Phase::Working | Phase::Confirm => self.stop_now(),
                _ => self.press_main(),
            }
        }

        #[unsafe(method(stop:))]
        fn stop(&self, _s: Option<&AnyObject>) {
            self.stop_now();
        }

        #[unsafe(method(pressMain:))]
        fn on_main(&self, _s: Option<&AnyObject>) {
            self.press_main();
        }

        #[unsafe(method(tick:))]
        fn tick(&self, _s: Option<&AnyObject>) {
            let (phase, quiet, len, planned) = {
                let s = STATE.lock().unwrap();
                let quiet = s.since.map(|t| t.elapsed()).unwrap_or_default();
                let len = s.detail.chars().count() as u64;
                (s.phase, quiet, len, !s.steps.is_empty())
            };
            match phase {
                Phase::Listening if quiet > FORGOTTEN => self.fail("Mic ditutup karena lama diam"),
                Phase::Listening => {
                    if let Some(m) = self.ivars().mic.borrow().as_ref() {
                        let (level, talking) = m.level();
                        let bars = ((level + 60.0) / 6.0).clamp(0.0, 8.0) as usize;
                        let mut s = STATE.lock().unwrap();
                        s.meter = format!("{}{}", "▮".repeat(bars), "▯".repeat(8 - bars));
                        if talking {
                            s.since = Some(Instant::now());
                        }
                    }
                    self.render();
                }
                Phase::Finishing => {
                    let text = STATE.lock().unwrap().text.take();
                    match text {
                        Some(Ok(t)) => self.execute(t),
                        Some(Err(e)) => self.fail(&e),
                        None => self.render(),
                    }
                }
                Phase::Done if quiet > Duration::from_secs(6 + len / 15) => self.stop_now(),
                // An unfinished task stays visible until the user has read why.
                Phase::Failed if !planned && quiet > Duration::from_secs(6 + len / 15) => {
                    self.stop_now()
                }
                _ => self.render(),
            }
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars::default());
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        let ui = this.build(mtm);
        this.ivars().ui.replace(Some(ui));
        this
    }

    fn build(&self, mtm: MainThreadMarker) -> Ui {
        let rect = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(b) = item.button(mtm) {
            unsafe {
                b.setTarget(Some(self));
                b.setAction(Some(sel!(clicked:)));
            }
            b.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
            b.setToolTip(Some(ns_string!("Jhon (Option+Space)")));
        }
        let menu = NSMenu::new(mtm);
        unsafe {
            menu.addItemWithTitle_action_keyEquivalent(
                ns_string!("Keluar dari Jhon"),
                Some(sel!(terminate:)),
                ns_string!("q"),
            )
        };

        // Non-activating: clicking the popup must not steal focus from the app Jhon is driving.
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect(0.0, 0.0, W, 200.0),
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setLevel(NSStatusWindowLevel);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setHidesOnDeactivate(false);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        let bg = NSVisualEffectView::initWithFrame(
            NSVisualEffectView::alloc(mtm),
            rect(0.0, 0.0, W, 200.0),
        );
        bg.setMaterial(NSVisualEffectMaterial::Popover);
        bg.setState(NSVisualEffectState::Active);
        bg.setWantsLayer(true);
        if let Some(l) = bg.layer() {
            let _: () = unsafe { msg_send![&*l, setCornerRadius: 16.0f64] };
            let _: () = unsafe { msg_send![&*l, setMasksToBounds: true] };
        }

        let label = |width: f64, size: f64, bold: bool, lines| {
            let t = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
            t.setSelectable(false);
            t.setMaximumNumberOfLines(lines);
            t.setPreferredMaxLayoutWidth(width);
            if let Some(c) = t.cell() {
                c.setTruncatesLastVisibleLine(true);
            }
            let font = if bold {
                NSFont::boldSystemFontOfSize(size)
            } else {
                NSFont::systemFontOfSize(size)
            };
            t.setFont(Some(&font));
            t
        };
        let row = |insets| {
            let r = NSStackView::new(mtm);
            r.setEdgeInsets(insets);
            r.widthAnchor()
                .constraintEqualToConstant(TEXT_W)
                .setActive(true);
            r
        };
        let insets = |v, h| NSEdgeInsets {
            top: v,
            left: h,
            bottom: v,
            right: h,
        };

        let title = label(TEXT_W, 13.0, true, 1);
        let heard = label(TEXT_W, 14.0, false, 3);
        let steps: Vec<_> = (0..ROWS).map(|_| label(TEXT_W, 13.0, false, 2)).collect();
        let detail = label(TEXT_W, 12.0, false, 4);

        let hint_text = label(TEXT_W - 24.0, 13.0, true, 6);
        hint_text.setTextColor(Some(&NSColor::whiteColor()));
        let hint = row(insets(9.0, 12.0));
        hint.addArrangedSubview(&hint_text);
        hint.setWantsLayer(true);
        if let Some(l) = hint.layer() {
            // Darker than the system red, so white text stays readable.
            let red = NSColor::colorWithSRGBRed_green_blue_alpha(0.76, 0.11, 0.11, 1.0).CGColor();
            let _: () = unsafe { msg_send![&*l, setBackgroundColor: &*red] };
            let _: () = unsafe { msg_send![&*l, setCornerRadius: 9.0f64] };
        }

        let button = |text: &NSString, action| {
            let b = unsafe {
                NSButton::buttonWithTitle_target_action(text, Some(self), Some(action), mtm)
            };
            b.widthAnchor()
                .constraintEqualToConstant(92.0)
                .setActive(true);
            b
        };
        let main = button(ns_string!("Mulai"), sel!(pressMain:));
        main.setBezelColor(Some(&NSColor::controlAccentColor()));
        let close = button(ns_string!("Tutup"), sel!(stop:));
        let buttons = row(insets(0.0, 0.0));
        buttons.addView_inGravity(&close, NSStackViewGravity::Trailing);
        buttons.addView_inGravity(&main, NSStackViewGravity::Trailing);

        // Hidden rows take no space, so the popup is exactly as tall as what it shows.
        let stack = NSStackView::new(mtm);
        stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
        stack.setAlignment(NSLayoutAttribute::Leading);
        stack.setSpacing(7.0);
        stack.setEdgeInsets(insets(14.0, 16.0));
        for v in [&title, &heard].into_iter().chain(&steps).chain([&detail]) {
            stack.addArrangedSubview(v);
        }
        stack.addArrangedSubview(&hint);
        stack.addArrangedSubview(&buttons);
        stack.setCustomSpacing_afterView(12.0, &heard);
        stack.setCustomSpacing_afterView(12.0, &detail);
        stack.setCustomSpacing_afterView(12.0, &hint);
        stack.setTranslatesAutoresizingMaskIntoConstraints(false);
        bg.addSubview(&stack);
        for c in [
            stack.topAnchor().constraintEqualToAnchor(&bg.topAnchor()),
            stack
                .leadingAnchor()
                .constraintEqualToAnchor(&bg.leadingAnchor()),
            stack.widthAnchor().constraintEqualToConstant(W),
        ] {
            c.setActive(true);
        }
        panel.setContentView(Some(&bg));
        Ui {
            item,
            menu,
            panel,
            title,
            heard,
            steps,
            detail,
            hint,
            hint_text,
            stack,
            close,
            main,
        }
    }

    /// The one main button: Mulai, Berhenti, or Lanjut during a confirmation.
    fn press_main(&self) {
        let phase = STATE.lock().unwrap().phase;
        match phase {
            Phase::Idle | Phase::Ready | Phase::Done | Phase::Failed | Phase::Reminder => {
                self.listen()
            }
            Phase::Listening => {
                let file = self.ivars().mic.borrow().as_ref().and_then(|m| m.finish());
                match file {
                    Some(f) => self.understand(f),
                    None => self.fail("Tidak ada suara yang terdengar"),
                }
            }
            Phase::Confirm | Phase::Waiting => {
                self.ivars().run.borrow().send_now.store(true, SeqCst)
            }
            Phase::Working | Phase::Finishing => {}
        }
    }

    /// Turns a recording into text on another thread. `tick` picks up the answer.
    fn understand(&self, file: PathBuf) {
        let session = {
            let mut s = STATE.lock().unwrap();
            s.session += 1;
            s.text = None;
            s.set(Phase::Finishing, "Memahami ucapan…".into());
            s.session
        };
        std::thread::spawn(move || {
            let text = hear::transcribe(&file);
            let mut s = STATE.lock().unwrap();
            if s.session == session {
                s.text = Some(text);
            }
        });
        self.render();
    }

    fn stop_now(&self) {
        {
            // Same lock as Run::show, so a dying run cannot reopen the popup.
            let mut s = STATE.lock().unwrap();
            self.ivars().run.borrow().cancel.store(true, SeqCst);
            s.set(Phase::Idle, String::new());
        }
        self.ivars().mic.replace(None);
        self.render();
    }

    fn fail(&self, msg: &str) {
        self.ivars().mic.replace(None);
        STATE.lock().unwrap().set(Phase::Failed, msg.into());
        self.render();
    }

    /// Shows the macOS prompts for anything missing. Returns what the user still has to do.
    fn missing_permission(&self, voice: bool) -> Option<&'static str> {
        if !mac::trusted(mac::BROWSER) {
            return Some(
                "Buka Privacy & Security > System & App Protection Override, tambah Jhon, pilih Brave.",
            );
        }
        if !voice {
            return None;
        }
        unsafe {
            match AVAudioApplication::sharedInstance().recordPermission() {
                AVAudioApplicationRecordPermission::Granted => None,
                AVAudioApplicationRecordPermission::Undetermined => {
                    let done = RcBlock::new(|_| {});
                    AVAudioApplication::requestRecordPermissionWithCompletionHandler(&done);
                    Some("Izinkan Microphone, lalu coba lagi.")
                }
                _ => Some("Nyalakan Jhon di Privacy & Security > Microphone."),
            }
        }
    }

    fn listen(&self) {
        STATE.lock().unwrap().clear();
        if let Some(m) = self.missing_permission(true) {
            return self.fail(m);
        }
        STATE.lock().unwrap().set(
            Phase::Listening,
            "Klik Berhenti kalau perintah sudah selesai.".into(),
        );
        self.ivars().mic.replace(None);
        match Mic::start() {
            Ok(m) => {
                self.ivars().mic.replace(Some(m));
                self.render();
            }
            Err(e) => self.fail(&e),
        }
    }

    fn execute(&self, command: String) {
        self.ivars().mic.replace(None);
        let raw = command;
        let command = memory::fix(&raw);
        eprintln!("heard: {raw}\n  read as: {command}");
        {
            let mut s = STATE.lock().unwrap();
            s.clear();
            s.heard = command.clone();
        }
        let d = NSUserDefaults::standardUserDefaults();
        let get =
            |k: &NSString, or: &str| d.stringForKey(k).map_or(or.to_owned(), |s| s.to_string());
        let run = Run::default();
        self.ivars().run.replace(run.clone());
        run.start(
            command,
            get(ns_string!("base_url"), "http://localhost:20128/v1"),
            get(ns_string!("model"), "token router/x-ai/grok-4.7"),
        );
        self.render();
    }

    fn render(&self) {
        let (phase, heard, detail, steps, step) = {
            let s = STATE.lock().unwrap();
            let detail = match s.phase {
                Phase::Listening => format!("{}\n{}", s.meter, s.detail),
                _ => s.detail.clone(),
            };
            (s.phase, s.heard.clone(), detail, s.steps.clone(), s.step)
        };
        let ui = self.ivars().ui.borrow();
        let Some(ui) = ui.as_ref() else { return };
        let (title, icon) = match phase {
            Phase::Idle => ("Jhon", "waveform"),
            Phase::Ready => ("Jhon siap", "waveform"),
            Phase::Listening => ("Jhon mendengarkan", "waveform.circle.fill"),
            Phase::Finishing => ("Sebentar", "waveform.circle.fill"),
            Phase::Working => ("Jhon bekerja", "ellipsis.circle.fill"),
            Phase::Confirm => ("Lanjutkan ini?", "exclamationmark.circle.fill"),
            Phase::Waiting => ("Jhon butuh lu", "exclamationmark.triangle.fill"),
            Phase::Done => ("Selesai", "checkmark.circle.fill"),
            Phase::Failed => ("Belum selesai", "xmark.circle.fill"),
            Phase::Reminder => ("Pengingat", "bell.fill"),
        };
        if let Some(b) = ui.item.button(self.mtm()) {
            let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(icon),
                Some(&NSString::from_str(title)),
            );
            b.setImage(img.as_deref());
        }
        ui.title.setStringValue(&NSString::from_str(title));
        // Long commands: show the newest words.
        let skip = heard.chars().count().saturating_sub(110);
        let tail: String = heard.chars().skip(skip).collect();
        let tail = if skip > 0 { format!("…{tail}") } else { tail };
        ui.heard.setStringValue(&NSString::from_str(&tail));
        ui.heard.setHidden(tail.is_empty());

        // Done, current and coming steps differ by symbol too, not only by brightness.
        let from = step
            .saturating_sub(ROWS - 3)
            .min(steps.len().saturating_sub(ROWS));
        for (i, row) in ui.steps.iter().enumerate() {
            let n = from + i;
            row.setHidden(n >= steps.len());
            let Some(text) = steps.get(n) else { continue };
            let done = phase == Phase::Done || n < step;
            let (dot, alpha) = match (done, n == step) {
                (true, _) => ("✓", 0.7),
                (_, true) if phase == Phase::Failed => ("✕", 1.0),
                (_, true) => ("●", 1.0),
                _ => ("○", 0.4),
            };
            row.setStringValue(&NSString::from_str(&format!("{dot}  {text}")));
            row.setAlphaValue(alpha);
            let font = if n == step && !done {
                NSFont::boldSystemFontOfSize(13.0)
            } else {
                NSFont::systemFontOfSize(13.0)
            };
            row.setFont(Some(&font));
        }

        let red = matches!(phase, Phase::Waiting | Phase::Failed) && !detail.is_empty();
        ui.hint.setHidden(!red);
        ui.detail.setHidden(red || detail.is_empty());
        for row in &ui.steps {
            ui.stack.setCustomSpacing_afterView(7.0, row);
        }
        if let Some(last) = ui.steps.get(steps.len().min(ROWS).wrapping_sub(1)) {
            ui.stack.setCustomSpacing_afterView(12.0, last);
        }
        let field = if red { &ui.hint_text } else { &ui.detail };
        field.setStringValue(&NSString::from_str(&detail));
        // Who and what is about to be sent, and the answer, must be easy to read.
        let color = if matches!(phase, Phase::Confirm | Phase::Done) {
            NSColor::labelColor()
        } else {
            NSColor::secondaryLabelColor()
        };
        ui.detail.setTextColor(Some(&color));
        ui.main.setHidden(matches!(
            phase,
            Phase::Working | Phase::Finishing | Phase::Reminder
        ));
        ui.main.setTitle(match phase {
            Phase::Listening => ns_string!("Berhenti"),
            Phase::Confirm | Phase::Waiting => ns_string!("Lanjut"),
            _ => ns_string!("Mulai"),
        });
        ui.close.setTitle(match phase {
            Phase::Ready | Phase::Done | Phase::Failed | Phase::Reminder => ns_string!("Tutup"),
            _ => ns_string!("Batal"),
        });

        let h = ui.stack.fittingSize().height;
        let mut frame = ui.panel.frame();
        if (frame.size.height - h).abs() > 0.5 {
            // Grows downwards, away from the menu bar.
            frame.origin.y += frame.size.height - h;
            frame.size.height = h;
            ui.panel.setFrame_display(frame, true);
        }

        // The timer exists only while the popup is open, so an idle Jhon uses no CPU.
        let mut timer = self.ivars().timer.borrow_mut();
        if phase == Phase::Idle {
            ui.panel.orderOut(None);
            if let Some(t) = timer.take() {
                t.invalidate();
            }
            return;
        }
        if timer.is_none() {
            self.place(ui);
            ui.panel.orderFrontRegardless();
            *timer = Some(unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    0.1,
                    self,
                    sel!(tick:),
                    None,
                    true,
                )
            });
        }
    }

    /// Under the menu bar icon, kept inside the right edge of the screen.
    fn place(&self, ui: &Ui) {
        let win = ui.item.button(self.mtm()).and_then(|b| b.window());
        let screen = win
            .as_ref()
            .and_then(|w| w.screen())
            .or_else(|| NSScreen::mainScreen(self.mtm()));
        let Some(area) = screen.map(|s| s.visibleFrame()) else {
            return;
        };
        let right = area.origin.x + area.size.width - W - 8.0;
        let x = win.map_or(right, |w| {
            w.frame().origin.x + w.frame().size.width / 2.0 - W / 2.0
        });
        let y = area.origin.y + area.size.height - ui.panel.frame().size.height - 6.0;
        ui.panel
            .setFrameOrigin(CGPoint::new(x.min(right).max(area.origin.x + 8.0), y));
    }
}

/// Jhon starts from Login Items, where stderr goes nowhere. Without a log, failures cannot be traced.
fn log_to_file() {
    unsafe extern "C" {
        fn dup2(from: i32, to: i32) -> i32;
    }
    let Some(home) = std::env::home_dir() else {
        return;
    };
    let path = home.join("Library/Logs/Jhon.log");
    let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 2_000_000);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path);
    if let Ok(f) = file {
        if big {
            let _ = f.set_len(0);
        }
        unsafe { dup2(f.as_raw_fd(), 2) };
        eprintln!("--- start {}", remind::now());
    }
}

fn main() {
    log_to_file();
    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let jhon = Controller::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*jhon)));
    jhon.render();

    let center = UNUserNotificationCenter::currentNotificationCenter();
    center.setDelegate(Some(ProtocolObject::from_ref(&*jhon)));
    remind::check();
    let clock = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            30.0,
            &jhon,
            sel!(checkReminders:),
            None,
            true,
        )
    };
    clock.setTolerance(10.0);

    let keys = GlobalHotKeyManager::new().expect("hotkey manager");
    if let Err(e) = keys.register(HotKey::new(Some(Modifiers::ALT), Code::Space)) {
        eprintln!("jhon: Option+Space dipakai aplikasi lain: {e}");
    }
    GlobalHotKeyEvent::set_event_handler(Some(|e: GlobalHotKeyEvent| {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        if e.state() == HotKeyState::Pressed {
            if let Some(d) = NSApplication::sharedApplication(mtm).delegate() {
                let _: () = unsafe { msg_send![&*d, hotkey: None::<&AnyObject>] };
            }
        }
    }));

    // Tests without a mic: `open Jhon.app --args --text "buka wa"`, or `--hear FILE.wav`.
    let arg = |name: &str| std::env::args().skip_while(|a| a != name).nth(1);
    if let Some(m) = (arg("--text").or(arg("--hear"))).and_then(|_| jhon.missing_permission(false))
    {
        jhon.fail(m);
    } else if let Some(cmd) = arg("--text") {
        jhon.execute(cmd);
    } else if let Some(f) = arg("--hear") {
        jhon.understand(f.into());
    }
    app.run();
}
