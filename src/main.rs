//! Jhon: menu bar voice assistant. Click the icon, press Mulai, speak, press Berhenti, Jhon does it.

mod brain;
mod mac;
mod remind;

use block2::RcBlock;
use brain::Run;
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
    sel,
};
use objc2_app_kit::*;
use objc2_avf_audio::{
    AVAudioApplication, AVAudioApplicationRecordPermission, AVAudioEngine, AVAudioPCMBuffer,
    AVAudioTime,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSError, NSLocale, NSObject, NSObjectProtocol, NSString, NSTimer, NSUserDefaults,
    ns_string,
};
use objc2_speech::*;
use objc2_user_notifications::{
    UNNotification, UNNotificationPresentationOptions, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    sync::{Mutex, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

const W: f64 = 340.0;
const H: f64 = 196.0;
/// After Berhenti, how long to wait for the last words to be transcribed.
const LAST_WORDS: Duration = Duration::from_secs(2);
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
    Done,
    Failed,
    Reminder,
}

/// Shared between the UI, the speech callback and the agent thread.
pub struct State {
    phase: Phase,
    heard: String,
    /// Finished sentences. `heard` is this plus the sentence being spoken.
    kept: String,
    detail: String,
    since: Option<Instant>,
    /// Counts recognition sessions, so a replaced one cannot write here any more.
    session: u32,
    /// The current recognition session ended.
    ended: bool,
}

/// Speech restarts its text after a pause. Returns the finished part when that happened.
fn restarted(before: &str, now: &str) -> bool {
    before.split_whitespace().count() >= 2 && now.chars().count() * 2 < before.chars().count()
}

fn join(a: &str, b: &str) -> String {
    format!("{a} {b}").trim().to_owned()
}

impl State {
    fn hear(&mut self, text: &str) {
        let before = self.heard[self.kept.len()..].trim().to_owned();
        if text.is_empty() || text == before {
            return;
        }
        if restarted(&before, text) {
            self.kept = self.heard.clone();
        }
        self.heard = join(&self.kept, text);
        self.since = Some(Instant::now());
    }

    pub fn set(&mut self, phase: Phase, detail: String) {
        if self.phase != phase || self.detail != detail {
            (self.phase, self.detail, self.since) = (phase, detail, Some(Instant::now()));
        }
    }
}

pub static STATE: Mutex<State> = Mutex::new(State {
    phase: Phase::Idle,
    heard: String::new(),
    kept: String::new(),
    detail: String::new(),
    since: None,
    session: 0,
    ended: false,
});

struct Mic {
    engine: Retained<AVAudioEngine>,
    request: Retained<SFSpeechAudioBufferRecognitionRequest>,
    task: Retained<SFSpeechRecognitionTask>,
    open: Cell<bool>,
}

impl Mic {
    fn start() -> Result<Mic, String> {
        unsafe {
            let locale = NSLocale::initWithLocaleIdentifier(NSLocale::alloc(), ns_string!("id-ID"));
            let rec = SFSpeechRecognizer::initWithLocale(SFSpeechRecognizer::alloc(), &locale)
                .filter(|r| r.isAvailable())
                .ok_or("Speech bahasa Indonesia tidak tersedia, cek internet")?;
            let request = SFSpeechAudioBufferRecognitionRequest::new();
            request.setShouldReportPartialResults(true);
            request.setContextualStrings(&NSArray::from_retained_slice(
                &[
                    "WhatsApp",
                    "WA",
                    "chat",
                    "YouTube",
                    "channel",
                    "Brave",
                    "Jhon",
                    "I love you",
                ]
                .map(NSString::from_str),
            ));
            let engine = AVAudioEngine::new();
            let input = engine.inputNode();
            let format = input.outputFormatForBus(0);
            if format.sampleRate() == 0.0 || format.channelCount() == 0 {
                return Err("Mikrofon tidak ditemukan".into());
            }
            let sink = request.clone();
            let tap = RcBlock::new(
                move |buf: NonNull<AVAudioPCMBuffer>, _: NonNull<AVAudioTime>| {
                    sink.appendAudioPCMBuffer(buf.as_ref());
                },
            );
            input.installTapOnBus_bufferSize_format_block(
                0,
                1024,
                Some(&format),
                RcBlock::as_ptr(&tap),
            );
            engine.prepare();
            engine
                .startAndReturnError()
                .map_err(|e| e.localizedDescription().to_string())?;
            let (session, started) = {
                let mut s = STATE.lock().unwrap();
                s.session += 1;
                s.ended = false;
                s.kept = s.heard.clone();
                (s.session, Instant::now())
            };
            let on_result = RcBlock::new(
                move |res: *mut SFSpeechRecognitionResult, err: *mut NSError| {
                    let mut s = STATE.lock().unwrap();
                    let live = matches!(s.phase, Phase::Listening | Phase::Finishing);
                    if s.session != session || !live {
                        return;
                    }
                    if let Some(r) = res.as_ref() {
                        s.hear(&r.bestTranscription().formattedString().to_string());
                        s.ended |= r.isFinal();
                    } else if let Some(e) = err.as_ref() {
                        // Long silence also ends a session. Only an instant error is a real failure.
                        if s.phase == Phase::Listening && started.elapsed().as_secs() < 2 {
                            let why = format!("Speech: {}", e.localizedDescription());
                            s.set(Phase::Failed, why);
                        }
                        s.ended = true;
                    }
                },
            );
            let task = rec.recognitionTaskWithRequest_resultHandler(&request, &on_result);
            Ok(Mic {
                engine,
                request,
                task,
                open: Cell::new(true),
            })
        }
    }

    /// Closes the microphone but lets the recogniser finish the last words.
    fn close(&self) {
        if self.open.replace(false) {
            unsafe {
                self.engine.inputNode().removeTapOnBus(0);
                self.engine.stop();
                self.request.endAudio();
            }
        }
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.close();
        unsafe { self.task.cancel() };
    }
}

struct Ui {
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    panel: Retained<NSPanel>,
    title: Retained<NSTextField>,
    heard: Retained<NSTextField>,
    detail: Retained<NSTextField>,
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
                if phase == Phase::Idle {
                    let mut s = STATE.lock().unwrap();
                    s.heard.clear();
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
            let (phase, quiet, heard, len, ended) = {
                let s = STATE.lock().unwrap();
                let quiet = s.since.map(|t| t.elapsed()).unwrap_or_default();
                (s.phase, quiet, s.heard.clone(), s.detail.chars().count(), s.ended)
            };
            match phase {
                Phase::Listening if quiet > FORGOTTEN => self.fail("Mic ditutup karena lama diam"),
                // Recognition sessions end by themselves on long commands. Keep listening.
                Phase::Listening if ended => self.open_mic(),
                Phase::Finishing if ended || quiet > LAST_WORDS => {
                    if heard.is_empty() {
                        self.fail("Tidak ada suara yang terdengar")
                    } else {
                        self.execute(heard)
                    }
                }
                Phase::Done if quiet > Duration::from_secs(5) => self.stop_now(),
                Phase::Failed if quiet > Duration::from_secs(6 + len as u64 / 20) => self.stop_now(),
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
            rect(0.0, 0.0, W, H),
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
        let bg =
            NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), rect(0.0, 0.0, W, H));
        bg.setMaterial(NSVisualEffectMaterial::Popover);
        bg.setState(NSVisualEffectState::Active);
        bg.setWantsLayer(true);
        if let Some(l) = bg.layer() {
            let _: () = unsafe { msg_send![&*l, setCornerRadius: 16.0f64] };
            let _: () = unsafe { msg_send![&*l, setMasksToBounds: true] };
        }

        let label = |frame, size: f64, bold: bool, dim: bool, lines| {
            let t = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
            t.setFrame(frame);
            t.setSelectable(false);
            t.setMaximumNumberOfLines(lines);
            let font = if bold {
                NSFont::boldSystemFontOfSize(size)
            } else {
                NSFont::systemFontOfSize(size)
            };
            t.setFont(Some(&font));
            if dim {
                t.setTextColor(Some(&NSColor::secondaryLabelColor()));
            }
            bg.addSubview(&t);
            t
        };
        let title = label(rect(16.0, H - 36.0, W - 32.0, 20.0), 13.0, true, false, 1);
        let heard = label(rect(16.0, H - 96.0, W - 32.0, 56.0), 14.0, false, false, 3);
        let detail = label(rect(16.0, 46.0, W - 32.0, 50.0), 12.0, false, true, 3);
        let button = |text: &NSString, action, x| {
            let b = unsafe {
                NSButton::buttonWithTitle_target_action(text, Some(self), Some(action), mtm)
            };
            b.setFrame(rect(x, 10.0, 96.0, 28.0));
            bg.addSubview(&b);
            b
        };
        let main = button(ns_string!("Mulai"), sel!(pressMain:), W - 108.0);
        main.setBezelColor(Some(&NSColor::controlAccentColor()));
        let close = button(ns_string!("Tutup"), sel!(stop:), W - 208.0);
        panel.setContentView(Some(&bg));
        Ui {
            item,
            menu,
            panel,
            title,
            heard,
            detail,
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
                if let Some(m) = self.ivars().mic.borrow().as_ref() {
                    m.close();
                }
                let mut s = STATE.lock().unwrap();
                s.set(Phase::Finishing, "Memproses ucapan…".into());
                drop(s);
                self.render();
            }
            Phase::Confirm => self.ivars().run.borrow().send_now.store(true, SeqCst),
            Phase::Working | Phase::Finishing => {}
        }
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
            match SFSpeechRecognizer::authorizationStatus() {
                SFSpeechRecognizerAuthorizationStatus::Authorized => {}
                SFSpeechRecognizerAuthorizationStatus::NotDetermined => {
                    SFSpeechRecognizer::requestAuthorization(&RcBlock::new(|_| {}));
                    return Some("Izinkan Speech Recognition, lalu coba lagi.");
                }
                _ => return Some("Nyalakan Jhon di Privacy & Security > Speech Recognition."),
            }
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
        STATE.lock().unwrap().heard.clear();
        if let Some(m) = self.missing_permission(true) {
            return self.fail(m);
        }
        STATE.lock().unwrap().set(
            Phase::Listening,
            "Mic terbuka. Klik Berhenti kalau perintah sudah selesai.".into(),
        );
        self.open_mic();
    }

    fn open_mic(&self) {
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
        eprintln!("heard: {command}");
        STATE.lock().unwrap().heard = command.clone();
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
        let (phase, heard, detail) = {
            let s = STATE.lock().unwrap();
            (s.phase, s.heard.clone(), s.detail.clone())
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
            Phase::Done => ("Selesai", "checkmark.circle.fill"),
            Phase::Failed => ("Berhenti", "xmark.circle.fill"),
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
        ui.detail.setStringValue(&NSString::from_str(&detail));
        // Who and what is about to be sent must be easy to read.
        let color = if phase == Phase::Confirm {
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
            Phase::Confirm => ns_string!("Lanjut"),
            _ => ns_string!("Mulai"),
        });
        ui.close.setTitle(match phase {
            Phase::Ready | Phase::Done | Phase::Failed | Phase::Reminder => ns_string!("Tutup"),
            _ => ns_string!("Batal"),
        });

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
        let y = area.origin.y + area.size.height - H - 6.0;
        ui.panel
            .setFrameOrigin(CGPoint::new(x.min(right).max(area.origin.x + 8.0), y));
    }
}

fn main() {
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

    // `open Jhon.app --args --text "buka wa"` runs a typed command, for testing without a mic.
    let mut args = std::env::args().skip_while(|a| a != "--text").skip(1);
    if let Some(cmd) = args.next() {
        match jhon.missing_permission(false) {
            Some(m) => jhon.fail(m),
            None => jhon.execute(cmd),
        }
    }
    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_survives_pauses_and_corrections() {
        let mut s = State {
            phase: Phase::Listening,
            heard: String::new(),
            kept: String::new(),
            detail: String::new(),
            since: None,
            session: 1,
            ended: false,
        };
        for t in [
            "buka",
            "buka YouTube",
            "buka YouTube terus",
            "buka YouTube lalu",
        ] {
            s.hear(t);
        }
        assert_eq!(s.heard, "buka YouTube lalu");
        for t in ["cari", "cari channel"] {
            s.hear(t);
        }
        assert_eq!(s.heard, "buka YouTube lalu cari channel");
    }
}
