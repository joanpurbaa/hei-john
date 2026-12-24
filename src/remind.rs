//! Reminders live in one Obsidian note. Jhon checks it regularly and notifies when a line is due.
//! The note is the only storage, so edits made in Obsidian count.

use crate::{Phase, STATE};
use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_foundation::{NSDate, NSDateFormatter, NSError, NSLocale, NSString};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
    UNNotificationRequest, UNNotificationSettings, UNNotificationSound, UNUserNotificationCenter,
};
use std::{
    fs, io,
    path::PathBuf,
    ptr::NonNull,
    sync::{Mutex, mpsc},
    time::Duration,
};

const SORTABLE: &str = "yyyy-MM-dd HH:mm";
const SENT: &str = "🔔";
const HEADER: &str = "# Pengingat Jhon

Centang kalau sudah beres. 🔔 berarti notifnya sudah dikirim. Buat menunda, ganti waktunya dan hapus 🔔.

";

/// Every read-then-write of the note holds this, because notifications finish on other threads.
static NOTE: Mutex<()> = Mutex::new(());

fn path() -> Result<PathBuf, String> {
    let vault = std::env::home_dir()
        .ok_or("folder home tidak ketemu")?
        .join("Documents/Obsidian Vault");
    if !vault.is_dir() {
        return Err(format!(
            "vault Obsidian tidak bisa dibuka: {}",
            vault.display()
        ));
    }
    Ok(vault.join("Jhon/Pengingat.md"))
}

fn formatter(pattern: &str, locale: &str) -> objc2::rc::Retained<NSDateFormatter> {
    let f = NSDateFormatter::new();
    f.setLocale(Some(&NSLocale::localeWithLocaleIdentifier(
        &NSString::from_str(locale),
    )));
    f.setDateFormat(Some(&NSString::from_str(pattern)));
    f
}

/// Local time in a form that sorts as text.
fn now() -> String {
    formatter(SORTABLE, "en_US_POSIX")
        .stringFromDate(&NSDate::now())
        .to_string()
}

/// "Sabtu 26 Desember 2026, 10:00". None when the time does not exist.
fn spoken(time: &str) -> Option<String> {
    let f = formatter(SORTABLE, "en_US_POSIX");
    let date = f.dateFromString(&NSString::from_str(time))?;
    // Rejects anything the parser had to guess, so text comparison stays correct.
    (f.stringFromDate(&date).to_string() == time).then(|| {
        formatter("EEEE d MMMM yyyy, HH:mm", "id_ID")
            .stringFromDate(&date)
            .to_string()
    })
}

/// For the model: it cannot know the date by itself.
pub fn clock() -> String {
    let t = now();
    format!("{t} ({})", spoken(&t).unwrap_or_default())
}

/// Splits an open, not yet notified line into its text and time.
fn open_line(line: &str) -> Option<(&str, &str)> {
    let (text, rest) = line.trim().strip_prefix("- [ ] ")?.rsplit_once("(@")?;
    let (time, after) = rest.split_once(')')?;
    (!after.contains(SENT)).then_some((text.trim(), time.trim()))
}

fn save(text: &str) -> io::Result<()> {
    let path = path().map_err(io::Error::other)?;
    let tmp = path.with_file_name(".Pengingat.tmp");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&tmp, text)?;
    fs::rename(tmp, path)
}

fn load() -> io::Result<String> {
    match fs::read_to_string(path().map_err(io::Error::other)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        r => r,
    }
}

/// Calls back on another thread. The request's own answer can be stale, so read the real setting.
fn if_allowed(then: impl Fn(bool) + 'static) {
    let done = RcBlock::new(move |s: NonNull<UNNotificationSettings>| {
        let status = unsafe { s.as_ref() }.authorizationStatus();
        then(matches!(
            status,
            UNAuthorizationStatus::Authorized | UNAuthorizationStatus::Provisional
        ));
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .getNotificationSettingsWithCompletionHandler(&done);
}

/// Asks the first time. Waits for the user's answer, so call it from the agent thread only.
fn may_notify() -> bool {
    let (tx, rx) = mpsc::channel();
    let asked = tx.clone();
    let done = RcBlock::new(move |_: Bool, _: *mut NSError| {
        let _ = asked.send(false);
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &done,
        );
    let _ = rx.recv_timeout(Duration::from_secs(60));
    if_allowed(move |ok| {
        let _ = tx.send(ok);
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}

/// Reminders only fire while Jhon runs, so it has to start with the Mac.
fn start_at_login() -> bool {
    unsafe {
        let me = SMAppService::mainAppService();
        match me.status() {
            SMAppServiceStatus::Enabled => true,
            // The user switched it off in Login Items. Respect that.
            SMAppServiceStatus::RequiresApproval => false,
            _ => me.registerAndReturnError().is_ok(),
        }
    }
}

pub fn add(time: &str, text: &str) -> Result<String, String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let when = spoken(time).ok_or("format waktu harus YYYY-MM-DD HH:MM")?;
    if text.is_empty() {
        return Err("isi pengingat kosong".into());
    }
    if time <= now().as_str() {
        return Err(format!("{when} sudah lewat"));
    }
    {
        let _lock = NOTE.lock().unwrap();
        let mut note = load().map_err(|e| format!("catatan tidak bisa dibaca: {e}"))?;
        if note.is_empty() {
            note = HEADER.into();
        }
        if !note.ends_with('\n') {
            note.push('\n');
        }
        note += &format!("- [ ] {text} (@{time})\n");
        save(&note).map_err(|e| format!("catatan tidak bisa ditulis: {e}"))?;
    }
    let mut out = format!("tersimpan di Obsidian untuk {when}");
    if !may_notify() {
        out += ". Notifikasi macOS untuk Jhon mati, jadi pengingat akan muncul di popup Jhon";
    }
    if !start_at_login() {
        out += ". TAPI Jhon tidak otomatis jalan saat Mac menyala, user harus menyalakannya di System Settings > General > Login Items";
    }
    Ok(out)
}

/// Sends every due reminder. A time that passed while the Mac slept is due as soon as it wakes.
pub fn check() {
    let note = {
        let _lock = NOTE.lock().unwrap();
        match load() {
            Ok(n) => n,
            Err(e) => return eprintln!("remind: {e}"),
        }
    };
    let now = now();
    let due: Vec<(String, String, String)> = note
        .lines()
        .filter_map(|line| {
            let (text, time) = open_line(line)?;
            let when = spoken(time)?;
            (time <= now.as_str()).then(|| (line.to_owned(), text.to_owned(), when))
        })
        .collect();
    if due.is_empty() {
        return;
    }
    // Without permission macOS swallows notifications silently, so use Jhon's own popup.
    if_allowed(move |ok| {
        if !ok {
            return popup(&due[0]);
        }
        for (line, text, when) in &due {
            notify(line.clone(), text, when);
        }
    });
}

/// One at a time, and only when the popup is free. The rest wait for the next check.
fn popup((line, text, when): &(String, String, String)) {
    let mut s = STATE.lock().unwrap();
    if s.phase != Phase::Idle {
        return;
    }
    s.heard = text.clone();
    s.set(Phase::Reminder, format!("Lu minta diingetin: {when}"));
    sent(line);
}

fn sent(line: &str) {
    let _lock = NOTE.lock().unwrap();
    let r = load().and_then(|note| save(&mark(&note, line)));
    eprintln!("remind: sent {line:?} {r:?}");
}

fn notify(line: String, text: &str, when: &str) {
    let c = UNMutableNotificationContent::new();
    c.setTitle(&NSString::from_str(text));
    c.setBody(&NSString::from_str(&format!("Lu minta diingetin: {when}")));
    c.setSound(Some(&UNNotificationSound::defaultSound()));
    let req = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(&line),
        &c,
        None,
    );
    // Marked only after macOS accepts it. Otherwise the next check tries again.
    let done = RcBlock::new(move |err: *mut NSError| {
        if let Some(e) = unsafe { err.as_ref() } {
            return eprintln!("remind: {}", e.localizedDescription());
        }
        sent(&line);
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&req, Some(&done));
}

fn mark(note: &str, line: &str) -> String {
    note.split_inclusive('\n')
        .map(|l| match l.trim_end_matches(['\n', '\r']) {
            body if body == line => format!("{body} {SENT}{}", &l[body.len()..]),
            _ => l.to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_open_lines_are_pending() {
        let line = "- [ ] follow up lomba (GDGoC) IPB (@2026-12-26 10:00)";
        assert_eq!(
            open_line(line),
            Some(("follow up lomba (GDGoC) IPB", "2026-12-26 10:00"))
        );
        assert_eq!(open_line(&line.replace("[ ]", "[x]")), None);
        assert_eq!(open_line("- [ ] tanpa waktu"), None);
        let note = format!("# Judul\n{line}\n- [ ] lain (@2026-12-27 09:00)");
        let marked = mark(&note, line);
        assert_eq!(marked.lines().filter_map(open_line).count(), 1);
        assert_eq!(marked.replace(" 🔔", ""), note);
    }

    #[test]
    fn times_must_be_exact() {
        assert_eq!(
            spoken("2026-12-26 10:00").unwrap(),
            "Sabtu 26 Desember 2026, 10:00"
        );
        for bad in [
            "2026-12-26",
            "2026-02-30 10:00",
            "2026-12-26 25:00",
            "2026-1-2 9:00",
            "besok",
        ] {
            assert_eq!(spoken(bad), None, "{bad}");
        }
    }
}
