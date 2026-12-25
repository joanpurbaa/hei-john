//! Reads the front window through the Accessibility API and sends mouse/keyboard input.

use objc2_app_kit::NSWorkspace;
use objc2_application_services::{
    AXCopyMultipleAttributeOptions, AXError, AXIsProcessTrustedWithOptions, AXUIElement, AXValue,
    AXValueType,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton,
    CGScrollEventUnit, CGWarpMouseCursorPosition, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowOwnerName,
};
use std::{
    cell::Cell,
    process::Command,
    ptr::{self, NonNull},
    thread::sleep,
    time::{Duration, Instant},
};

type El = CFRetained<AXUIElement>;
type Res<T> = Result<T, String>;

pub const BROWSER: &str = "com.brave.Browser";
const MAX_LINES: usize = 300;
const MAX_VISITS: usize = 6000;

fn ms(n: u64) {
    sleep(Duration::from_millis(n));
}

pub struct Node {
    el: El,
    role: String,
    subrole: String,
    pub label: String,
    pub value: String,
    frame: CGRect,
    kids: Vec<El>,
}

/// macOS 27.3 grants Accessibility per target app; older versions ignore the target key.
pub fn trusted(bundle: &str) -> bool {
    let keys = [
        "AXTrustedCheckOptionPrompt",
        "AXTrustedCheckOptionTargetBundleIdentifier",
    ]
    .map(CFString::from_static_str);
    let bundle = CFString::from_str(bundle);
    let vals: [&CFType; 2] = [CFBoolean::new(true).as_ref(), (*bundle).as_ref()];
    let opts = CFDictionary::from_slices(&[&*keys[0], &*keys[1]], &vals);
    unsafe { AXIsProcessTrustedWithOptions(Some(opts.as_opaque())) }
}

fn attr(el: &AXUIElement, name: &str) -> Option<CFRetained<CFType>> {
    let mut out: *const CFType = ptr::null();
    let err =
        unsafe { el.copy_attribute_value(&CFString::from_str(name), NonNull::from(&mut out)) };
    let out = NonNull::new(out.cast_mut())?;
    (err == AXError::Success).then(|| unsafe { CFRetained::from_raw(out) })
}

fn attr_el(el: &AXUIElement, name: &str) -> Option<El> {
    attr(el, name)?.downcast::<AXUIElement>().ok()
}

fn node(el: &El) -> Option<Node> {
    let names = [
        "AXRole",
        "AXSubrole",
        "AXTitle",
        "AXDescription",
        "AXPlaceholderValue",
        "AXValue",
        "AXPosition",
        "AXSize",
        "AXChildren",
    ]
    .map(CFString::from_static_str);
    let names = CFArray::from_retained_objects(&names);
    let mut out: *const CFArray = ptr::null();
    let err = unsafe {
        el.copy_multiple_attribute_values(
            names.as_opaque(),
            AXCopyMultipleAttributeOptions(0),
            NonNull::from(&mut out),
        )
    };
    let out = NonNull::new(out.cast_mut())?;
    let vals: CFRetained<CFArray> = unsafe { CFRetained::from_raw(out) };
    if err != AXError::Success {
        return None;
    }
    // Missing attributes come back as an AXValue holding an error, so downcasts just fail.
    let vals = unsafe { vals.cast_unchecked::<CFType>() };
    let text = |i: usize| {
        vals.get(i)
            .and_then(|v| v.downcast::<CFString>().ok())
            .map(|s| s.to_string().trim().to_owned())
            .unwrap_or_default()
    };
    let (mut pos, mut size) = (CGPoint::ZERO, CGSize::ZERO);
    if let Some(v) = vals.get(6).and_then(|v| v.downcast::<AXValue>().ok()) {
        unsafe { v.value(AXValueType::CGPoint, NonNull::from(&mut pos).cast()) };
    }
    if let Some(v) = vals.get(7).and_then(|v| v.downcast::<AXValue>().ok()) {
        unsafe { v.value(AXValueType::CGSize, NonNull::from(&mut size).cast()) };
    }
    let kids = vals
        .get(8)
        .and_then(|v| v.downcast::<CFArray>().ok())
        .map(|a| {
            let a = unsafe { a.cast_unchecked::<CFType>() };
            a.iter()
                .filter_map(|k| k.downcast::<AXUIElement>().ok())
                .collect()
        })
        .unwrap_or_default();
    let label = [text(2), text(3), text(4)]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    Some(Node {
        el: el.clone(),
        role: text(0),
        subrole: text(1),
        label,
        value: text(5),
        frame: CGRect::new(pos, size),
        kids,
    })
}

fn front_bundle() -> String {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication();
    app.and_then(|a| a.bundleIdentifier())
        .map(|b| b.to_string())
        .unwrap_or_default()
}

fn front() -> Option<(i32, String)> {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let name = app
        .localizedName()
        .map(|n| n.to_string())
        .unwrap_or_default();
    Some((app.processIdentifier(), name))
}

fn center(r: CGRect) -> CGPoint {
    CGPoint::new(
        r.origin.x + r.size.width / 2.0,
        r.origin.y + r.size.height / 2.0,
    )
}

fn overlaps(a: CGRect, b: CGRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

fn contains(r: CGRect, p: CGPoint) -> bool {
    p.x >= r.origin.x
        && p.x < r.origin.x + r.size.width
        && p.y >= r.origin.y
        && p.y < r.origin.y + r.size.height
}

fn clip(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= n {
        s
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

fn is_text_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

fn is_press_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXLink"
            | "AXMenuItem"
            | "AXMenuButton"
            | "AXPopUpButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXDisclosureTriangle"
    )
}

// ponytail: word list, Indonesian + English only. Add words when another app or language needs it.
const RISKY: &[&str] = &[
    "send",
    "kirim",
    "kirimkan",
    "submit",
    "post",
    "posting",
    "publish",
    "terbitkan",
    "reply",
    "balas",
    "delete",
    "hapus",
    "remove",
    "discard",
    "buang",
    "pay",
    "bayar",
    "buy",
    "beli",
    "purchase",
    "checkout",
    "transfer",
    "confirm",
    "konfirmasi",
    "block",
    "blokir",
    "call",
    "panggil",
    "panggilan",
    "telepon",
];

/// True when pressing something with this role and label needs the user's countdown.
fn risky(role: &str, label: &str) -> bool {
    let low = label.to_lowercase();
    let words: Vec<_> = low
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    // Long non-button text is content (a chat preview), not an action.
    words.iter().any(|w| RISKY.contains(w)) && (is_press_role(role) || words.len() <= 3)
}

/// Return sends messages in most apps, so every field except a search/address box is risky.
fn return_is_risky(role: &str, subrole: &str, label: &str) -> bool {
    if !is_text_role(role) {
        return risky(role, label);
    }
    let l = label.to_lowercase();
    let search = ["search", "cari", "telusuri", "address and"]
        .iter()
        .any(|w| l.contains(w));
    !(subrole == "AXSearchField" || role == "AXSearchField" || search)
}

/// What is about to be sent, read from the screen instead of from the model's claim.
#[derive(PartialEq, Clone, Debug)]
pub struct Pending {
    pub target: String,
    pub text: String,
}

#[derive(Default)]
pub struct Screen {
    pid: i32,
    els: Vec<El>,
    last: Cell<Option<CGPoint>>,
    /// The browser tab this command works in.
    tab: Option<El>,
    /// Bundle ID and name of the app this command works in.
    home: Option<(String, String)>,
    /// The page inside the window, or the whole window.
    view: CGRect,
}

/// macOS asks for a password or Touch ID in a window of its own.
pub fn password_dialog() -> bool {
    let Some(list) = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, 0) else {
        return false;
    };
    let list = unsafe { list.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    list.iter().any(|w| {
        let owner = w.get(unsafe { kCGWindowOwnerName });
        let owner = owner
            .and_then(|o| o.downcast::<CFString>().ok())
            .map(|o| o.to_string());
        matches!(owner.as_deref(), Some("SecurityAgent" | "coreautha"))
    })
}

fn host(url: &str) -> &str {
    let u = url.split_once("://").map_or(url, |(_, r)| r);
    let h = u.split(['/', '?', '#']).next().unwrap_or("");
    h.strip_prefix("www.").unwrap_or(h)
}

impl Screen {
    /// Remembers the front app as the one this command works in.
    pub fn settle_here(&mut self) {
        self.home = front().map(|(_, name)| (front_bundle(), name));
    }

    /// Name of the app the user left. None while it is still in front.
    pub fn away(&self) -> Option<String> {
        let (id, name) = self.home.as_ref()?;
        (front_bundle() != *id).then(|| name.clone())
    }

    pub fn come_back(&self) {
        if let Some((id, _)) = &self.home {
            let _ = open(&["-b", id]);
            ms(800);
        }
    }

    /// Fails when the user (or a popup) moved another app to the front.
    fn guard(&self) -> Res<()> {
        match front() {
            Some((pid, _)) if pid == self.pid => Ok(()),
            Some((_, name)) => Err(format!(
                "aplikasi depan berubah jadi {name}, baca layar lagi"
            )),
            None => Err("tidak ada aplikasi di depan".into()),
        }
    }

    pub fn snapshot(&mut self) -> String {
        self.els.clear();
        let Some((pid, name)) = front() else {
            return "LAYAR kosong".into();
        };
        self.pid = pid;
        if !trusted(&front_bundle()) {
            return format!(
                "LAYAR {name}: Jhon belum diizinkan mengontrol aplikasi ini. Panggil ask_user, minta user menambah {name} untuk Jhon di System Settings > Privacy & Security > System & App Protection Override."
            );
        }
        let app = unsafe { AXUIElement::new_application(pid) };
        unsafe {
            app.set_messaging_timeout(2.0);
            // Chromium and Electron only expose page content after one of these is set.
            for a in ["AXEnhancedUserInterface", "AXManualAccessibility"] {
                app.set_attribute_value(&CFString::from_static_str(a), CFBoolean::new(true));
            }
        }
        let win = attr_el(&app, "AXFocusedWindow").or_else(|| attr_el(&app, "AXMainWindow"));
        let Some(win) = win.as_ref().and_then(node) else {
            return format!("LAYAR {name}: belum ada jendela");
        };
        let bounds = win.frame;
        self.view = bounds;
        let (mut above, mut below, mut found) = (false, false, false);
        let mut out = format!("LAYAR {name}, jendela \"{}\"\n", clip(&win.label, 100));
        // The flag marks page content, so a page's own tabs are not mistaken for browser tabs.
        let mut stack: Vec<(El, bool)> = win.kids.into_iter().rev().map(|k| (k, false)).collect();
        let (start, mut visits) = (Instant::now(), 0);
        while let Some((el, page)) = stack.pop() {
            visits += 1;
            if visits > MAX_VISITS || self.els.len() >= MAX_LINES || start.elapsed().as_secs() >= 5
            {
                out += "(terpotong)\n";
                break;
            }
            let Some(n) = node(&el) else { continue };
            let sized = n.frame.size.width > 1.0 && n.frame.size.height > 1.0;
            if n.role == "AXWebArea" && !page && !found {
                (found, self.view) = (true, n.frame);
            }
            if sized && !overlaps(n.frame, bounds) {
                if page {
                    below |= n.frame.origin.y >= bounds.origin.y + bounds.size.height;
                    above |= n.frame.origin.y + n.frame.size.height <= bounds.origin.y;
                }
                continue;
            }
            let shown = sized
                && (is_text_role(&n.role)
                    || is_press_role(&n.role)
                    || ((!n.label.is_empty() || !n.value.is_empty())
                        && matches!(
                            n.role.as_str(),
                            "AXStaticText" | "AXHeading" | "AXRow" | "AXCell" | "AXImage"
                        )));
            if shown {
                let tab = n.subrole == "AXTabButton" && !page;
                let role = if tab { "TabBrowser" } else { &n.role[2..] };
                out += &format!("[{}] {role}", self.els.len());
                if !n.label.is_empty() {
                    out += &format!(" \"{}\"", clip(&n.label, 120));
                }
                if !n.value.is_empty() && n.subrole != "AXSecureTextField" {
                    out += &format!(" = \"{}\"", clip(&n.value, 160));
                }
                out.push('\n');
                self.els.push(el);
            }
            // Typed text would otherwise show up as a separate element that looks like a search result.
            if !is_text_role(&n.role) {
                let page = page || n.role == "AXWebArea";
                stack.extend(n.kids.into_iter().rev().map(|k| (k, page)));
            }
        }
        if below {
            out += "(masih ada isi di BAWAH, pakai scroll down)\n";
        }
        if above {
            out += "(masih ada isi di ATAS, pakai scroll up)\n";
        }
        if let Some(f) = self.focused() {
            out += &format!("FOKUS {} \"{}\"\n", f.role, clip(&f.label, 80));
        }
        out
    }

    fn focused(&self) -> Option<Node> {
        let app = unsafe { AXUIElement::new_application(self.pid) };
        node(&attr_el(&app, "AXFocusedUIElement")?)
    }

    fn target(&self, id: usize) -> Res<(Node, CGPoint)> {
        self.guard()?;
        let el = self.els.get(id).ok_or("id tidak ada di layar terakhir")?;
        let n = node(el).ok_or("elemen sudah hilang, baca layar lagi")?;
        let p = center(n.frame);
        let app = unsafe { AXUIElement::new_application(self.pid) };
        let win = attr_el(&app, "AXFocusedWindow")
            .as_ref()
            .and_then(node)
            .ok_or("jendela hilang")?;
        if !contains(win.frame, p) {
            return Err("elemen di luar jendela".into());
        }
        Ok((n, p))
    }

    /// The selected tab button in the front window. Skips page content, so it is quick.
    // ponytail: only the horizontal strip at the top. With vertical tabs every open_url opens a new tab.
    fn selected_tab(&self) -> Option<El> {
        let app = unsafe { AXUIElement::new_application(self.pid) };
        let win = node(&attr_el(&app, "AXFocusedWindow")?)?;
        let top = win.frame.origin.y;
        let mut stack = win.kids;
        while let Some(el) = stack.pop() {
            let Some(n) = node(&el) else { continue };
            if n.subrole == "AXTabButton" {
                let on = attr(&el, "AXSelected").and_then(|v| v.downcast::<CFBoolean>().ok());
                // Popups such as Translate have tab buttons too, but lower down.
                if on.is_some_and(|v| v.as_bool()) && n.frame.origin.y - top < 60.0 {
                    return Some(el);
                }
            } else if n.role != "AXWebArea" {
                stack.extend(n.kids);
            }
        }
        None
    }

    /// Stays in this command's tab, or in a tab already on the same site. Otherwise opens one new tab.
    pub fn open_url(&mut self, url: &str) -> Res<()> {
        if !(url.starts_with("https://") || url.starts_with("http://"))
            || url.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("URL harus http/https tanpa spasi".into());
        }
        if front_bundle() == BROWSER {
            self.pid = front().map_or(0, |f| f.0);
            let now = self.selected_tab();
            self.press(37, CGEventFlags::MaskCommand); // Cmd+L
            ms(250);
            if let Some(bar) = self.focused().filter(|f| f.role == "AXTextField") {
                let mine = now.is_some() && now == self.tab;
                eprintln!("  tab: mine={mine} at {}", host(&bar.value));
                if mine || host(&bar.value) == host(url) {
                    self.type_raw(url);
                    self.press(117, CGEventFlags(0)); // drop the inline autocomplete
                    self.press(36, CGEventFlags(0));
                    ms(3000);
                    self.tab = self.selected_tab();
                    return Ok(());
                }
                self.press(53, CGEventFlags(0));
            }
        }
        open(&["-b", BROWSER, url])?;
        ms(3000);
        if front_bundle() == BROWSER {
            self.pid = front().map_or(0, |f| f.0);
            self.tab = self.selected_tab();
        }
        self.home = Some((BROWSER.into(), "Brave".into()));
        Ok(())
    }

    /// True while the window shows a password field.
    pub fn asks_password(&self) -> bool {
        let app = unsafe { AXUIElement::new_application(self.pid) };
        let mut stack: Vec<El> = attr_el(&app, "AXFocusedWindow").into_iter().collect();
        for _ in 0..MAX_VISITS {
            let Some(el) = stack.pop() else { break };
            let Some(n) = node(&el) else { continue };
            if n.subrole == "AXSecureTextField" {
                return true;
            }
            stack.extend(n.kids);
        }
        false
    }

    /// Scrolls most of a page, at the given element or in the middle of the page.
    pub fn scroll(&self, down: bool, id: Option<usize>) -> Res<()> {
        self.guard()?;
        let p = match id {
            Some(id) => self.target(id)?.1,
            None => center(self.view),
        };
        self.uncovered(p)?;
        let back = CGEvent::location(CGEvent::new(None).as_deref());
        CGWarpMouseCursorPosition(p);
        ms(60);
        let step = (self.view.size.height.min(1200.0) * 0.16) as i32;
        for _ in 0..5 {
            let d = if down { -step } else { step };
            let e = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 1, d, 0, 0);
            CGEvent::post(CGEventTapLocation::HIDEventTap, e.as_deref());
            ms(30);
        }
        ms(150);
        CGWarpMouseCursorPosition(back);
        ms(500);
        Ok(())
    }

    /// Short name of an element for the popup.
    pub fn name(&self, id: usize) -> String {
        let n = self.els.get(id).and_then(node);
        n.map(|n| {
            clip(
                if n.label.is_empty() {
                    &n.value
                } else {
                    &n.label
                },
                40,
            )
        })
        .unwrap_or_default()
    }

    pub fn click_risky(&self, id: usize) -> Res<bool> {
        let (n, p) = self.target(id)?;
        // An unlabeled icon can sit inside a Send button, so check what is really under the point too.
        let app = unsafe { AXUIElement::new_application(self.pid) };
        let mut hit: *const AXUIElement = ptr::null();
        unsafe { app.copy_element_at_position(p.x as f32, p.y as f32, NonNull::from(&mut hit)) };
        let hit: Option<El> =
            NonNull::new(hit.cast_mut()).map(|h| unsafe { CFRetained::from_raw(h) });
        for start in [Some(n.el.clone()), hit].into_iter().flatten() {
            let mut cur = Some(start);
            for depth in 0..5 {
                let Some(c) = cur.as_ref().and_then(node) else {
                    break;
                };
                if (depth == 0 || is_press_role(&c.role))
                    && (risky(&c.role, &c.label) || risky(&c.role, &c.value))
                {
                    return Ok(true);
                }
                cur = attr_el(&c.el, "AXParent");
            }
        }
        Ok(false)
    }

    pub fn click(&self, id: usize) -> Res<()> {
        let (n, p) = self.target(id)?;
        // Accessibility actions leave the user's cursor alone and cannot hit a covering window.
        // A second click on the same spot means the first did nothing, so use the mouse then.
        if self.last.replace(Some(p)) != Some(p) {
            let err = unsafe {
                if is_text_role(&n.role) {
                    let focused = CFString::from_static_str("AXFocused");
                    n.el.set_attribute_value(&focused, CFBoolean::new(true))
                } else {
                    n.el.perform_action(&CFString::from_static_str("AXPress"))
                }
            };
            if err == AXError::Success {
                ms(600);
                return Ok(());
            }
        }
        self.mouse_click(p)
    }

    /// Fails when another app covers this point.
    fn uncovered(&self, p: CGPoint) -> Res<()> {
        let mut hit: *const AXUIElement = ptr::null();
        let mut pid = self.pid;
        unsafe {
            let all = AXUIElement::new_system_wide();
            all.copy_element_at_position(p.x as f32, p.y as f32, NonNull::from(&mut hit));
            if let Some(h) = NonNull::new(hit.cast_mut()) {
                CFRetained::from_raw(h).pid(NonNull::from(&mut pid));
            }
        }
        if pid != self.pid {
            return Err("titik itu tertutup jendela aplikasi lain".into());
        }
        Ok(())
    }

    fn mouse_click(&self, p: CGPoint) -> Res<()> {
        self.uncovered(p)?;
        let back = CGEvent::location(CGEvent::new(None).as_deref());
        for t in [
            CGEventType::MouseMoved,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
        ] {
            let e = CGEvent::new_mouse_event(None, t, p, CGMouseButton::Left);
            CGEvent::set_integer_value_field(e.as_deref(), CGEventField::MouseEventClickState, 1);
            CGEvent::post(CGEventTapLocation::HIDEventTap, e.as_deref());
            ms(60);
        }
        CGWarpMouseCursorPosition(back);
        ms(600);
        Ok(())
    }

    pub fn type_text(&self, text: &str) -> Res<()> {
        self.guard()?;
        let f = self
            .focused()
            .ok_or("tidak ada kolom yang fokus, klik kolomnya dulu")?;
        if !is_text_role(&f.role) {
            return Err("fokus bukan di kolom teks, klik kolomnya dulu".into());
        }
        if f.subrole == "AXSecureTextField" {
            return Err("kolom password, Jhon tidak boleh mengisi. Panggil ask_user supaya user yang mengisi".into());
        }
        self.type_raw(text);
        ms(900);
        Ok(())
    }

    fn type_raw(&self, text: &str) {
        // Control characters could act as Return/Tab and bypass the confirmation.
        for c in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
            let mut buf = [0u16; 2];
            let units = c.encode_utf16(&mut buf);
            for down in [true, false] {
                let e = CGEvent::new_keyboard_event(None, 0, down);
                CGEvent::set_flags(e.as_deref(), CGEventFlags(0));
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        e.as_deref(),
                        units.len() as _,
                        units.as_ptr(),
                    )
                };
                CGEvent::post_to_pid(self.pid, e.as_deref());
            }
            ms(8);
        }
    }

    fn press(&self, code: u16, flags: CGEventFlags) {
        for down in [true, false] {
            let e = CGEvent::new_keyboard_event(None, code, down);
            CGEvent::set_flags(e.as_deref(), flags);
            CGEvent::post_to_pid(self.pid, e.as_deref());
            ms(20);
        }
    }

    pub fn key_risky(&self, key: &str) -> Res<bool> {
        self.guard()?;
        Ok(key == "return"
            && self
                .focused()
                .is_none_or(|f| return_is_risky(&f.role, &f.subrole, &f.label)))
    }

    pub fn key(&self, key: &str) -> Res<()> {
        self.guard()?;
        let (code, flags) = match key {
            "return" => (36, CGEventFlags(0)),
            "tab" => (48, CGEventFlags(0)),
            "escape" => (53, CGEventFlags(0)),
            "backspace" => (51, CGEventFlags(0)),
            "down" => (125, CGEventFlags(0)),
            "up" => (126, CGEventFlags(0)),
            "select_all" => (0, CGEventFlags::MaskCommand),
            _ => return Err("tombol tidak dikenal".into()),
        };
        self.press(code, flags);
        ms(600);
        Ok(())
    }

    /// Reads the focused message field. `text` is empty when it cannot be read.
    pub fn pending(&self) -> Res<Pending> {
        self.guard()?;
        let f = self.focused().filter(|f| is_text_role(&f.role));
        let app = unsafe { AXUIElement::new_application(self.pid) };
        let win = attr_el(&app, "AXFocusedWindow").as_ref().and_then(node);
        let title = win.map(|w| w.label).unwrap_or_default();
        Ok(match f {
            Some(f) if !f.label.is_empty() => Pending {
                target: f.label,
                text: f.value,
            },
            Some(f) => Pending {
                target: title,
                text: f.value,
            },
            None => Pending {
                target: title,
                text: String::new(),
            },
        })
    }
}

fn open(args: &[&str]) -> Res<()> {
    let o = Command::new("/usr/bin/open")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().into())
    }
}

/// True when the browser is in front, so its page may be read before the first step.
pub fn browser_in_front() -> bool {
    front_bundle() == BROWSER
}

pub fn open_app(name: &str) -> Res<()> {
    open(&["-a", name])?;
    ms(1500);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sending_needs_confirmation() {
        assert!(risky("AXButton", "Send"));
        assert!(risky("AXButton", "Kirim pesan ke Yosephine Sayang Banget"));
        assert!(risky("AXStaticText", "Kirim"));
        assert!(!risky("AXStaticText", "Yosephine"));
        assert!(!risky("AXRow", "Yosephine nanti aku beli makan dulu ya"));
        assert!(!risky("AXButton", "Sender info"));
    }

    #[test]
    fn same_site_is_recognised() {
        assert_eq!(
            host("https://www.youtube.com/@x/videos"),
            host("youtube.com/watch?v=1")
        );
        assert_eq!(host("http://127.0.0.1:8765/a"), "127.0.0.1:8765");
        assert_ne!(
            host("https://youtube.com.evil.id"),
            host("https://youtube.com")
        );
    }

    #[test]
    fn return_is_free_only_in_search() {
        assert!(return_is_risky(
            "AXTextArea",
            "",
            "Ketik pesan ke Yosephine"
        ));
        assert!(return_is_risky("AXTextField", "", ""));
        assert!(!return_is_risky(
            "AXTextArea",
            "",
            "Cari atau mulai chat baru"
        ));
        assert!(!return_is_risky("AXTextField", "AXSearchField", ""));
        assert!(return_is_risky("AXButton", "", "Send"));
    }
}
