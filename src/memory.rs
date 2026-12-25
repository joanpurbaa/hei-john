//! What Jhon knows about the user. Plain Obsidian notes, so the user can read and edit everything.

use crate::remind;
use std::{fs, io, path::PathBuf, sync::Mutex};

const MEMORY: &str = "Memori.md";
const HISTORY: &str = "Riwayat.md";
const FACTS: &str = "## Tentang Joan";
const WORDS: &str = "## Kosakata";
const HEARD_AS: &str = "(sering terdengar:";
const KEEP_HISTORY: usize = 200;

/// Held during every read-then-write of the two notes above.
static LOCK: Mutex<()> = Mutex::new(());

pub fn path(file: &str) -> Result<PathBuf, String> {
    let vault = std::env::home_dir()
        .ok_or("folder home tidak ketemu")?
        .join("Documents/Obsidian Vault");
    if !vault.is_dir() {
        return Err(format!(
            "vault Obsidian tidak bisa dibuka: {}",
            vault.display()
        ));
    }
    Ok(vault.join("Jhon").join(file))
}

pub fn load(file: &str) -> io::Result<String> {
    match fs::read_to_string(path(file).map_err(io::Error::other)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        r => r,
    }
}

pub fn save(file: &str, text: &str) -> io::Result<()> {
    let path = path(file).map_err(io::Error::other)?;
    let tmp = path.with_file_name(format!(".{file}.tmp"));
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&tmp, text)?;
    fs::rename(tmp, path)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn section<'a>(note: &'a str, name: &str) -> impl Iterator<Item = &'a str> {
    let lines = note.lines().skip_while(move |l| l.trim() != name).skip(1);
    lines
        .take_while(|l| !l.starts_with("## "))
        .filter_map(|l| l.trim().strip_prefix("- "))
}

/// Adds a line at the end of a section and drops the line it replaces. None when nothing changes.
fn insert(note: &str, name: &str, text: &str, replaces: &str) -> Option<String> {
    let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
    if section(note, name).any(|l| same(l, text)) {
        return None;
    }
    let mut out: Vec<&str> = note.lines().collect();
    let old = replaces.trim().trim_start_matches("- ");
    if !old.is_empty() {
        out.retain(|l| !l.trim().strip_prefix("- ").is_some_and(|l| same(l, old)));
    }
    let start = out
        .iter()
        .position(|l| l.trim() == name)
        .unwrap_or_else(|| {
            out.extend(["", name, ""]);
            out.len() - 2
        });
    let mut end = start + 1;
    while end < out.len() && !out[end].starts_with("## ") {
        end += 1;
    }
    while end > start + 1 && out[end - 1].trim().is_empty() {
        end -= 1;
    }
    let line = format!("- {text}");
    out.insert(end, &line);
    Some(out.join("\n") + "\n")
}

/// Passwords and codes must never end up in a note that is sent to the model every time.
fn secret(text: &str) -> bool {
    let low = text.to_lowercase();
    low.split(|c: char| !c.is_alphanumeric()).any(|w| {
        matches!(
            w,
            "password" | "passwd" | "sandi" | "otp" | "pin" | "cvv" | "token" | "passphrase"
        )
    })
}

pub fn remember(kind: &str, text: &str, replaces: &str) -> Result<String, String> {
    let text = one_line(text);
    if text.is_empty() || text.chars().count() > 300 {
        return Err("memori harus satu kalimat pendek".into());
    }
    if secret(&text) {
        return Err("rahasia seperti password atau PIN tidak boleh disimpan".into());
    }
    let name = if kind == "kosakata" { WORDS } else { FACTS };
    let _lock = LOCK.lock().unwrap();
    let note = load(MEMORY).map_err(|e| format!("memori tidak bisa dibaca: {e}"))?;
    let note = if note.is_empty() {
        "# Memori Jhon\n".into()
    } else {
        note
    };
    match insert(&note, name, &text, replaces) {
        None => Ok("sudah ada di memori".into()),
        Some(n) => save(MEMORY, &n)
            .map(|_| "tersimpan di memori".into())
            .map_err(|e| format!("memori tidak bisa ditulis: {e}")),
    }
}

/// The right spelling, plus the ways speech recognition tends to get it wrong.
fn vocabulary(note: &str) -> Vec<(String, Vec<String>)> {
    section(note, WORDS)
        .map(|l| match l.split_once(HEARD_AS) {
            Some((right, wrong)) => {
                let wrong = wrong.trim_end().trim_end_matches(')').split(',');
                let wrong = wrong.map(one_line).filter(|w| !w.is_empty()).collect();
                (one_line(right), wrong)
            }
            None => (one_line(l), vec![]),
        })
        .filter(|(right, _)| !right.is_empty())
        .collect()
}

/// Words the speech recogniser should expect.
pub fn words() -> Vec<String> {
    let note = load(MEMORY).unwrap_or_default();
    vocabulary(&note)
        .into_iter()
        .map(|(right, _)| right)
        .collect()
}

fn replace_word(text: &str, wrong: &str, right: &str) -> String {
    let (low, wrong) = (text.to_ascii_lowercase(), wrong.to_ascii_lowercase());
    let (mut out, mut pos) = (String::new(), 0);
    while let Some(i) = low[pos..].find(&wrong) {
        let (a, b) = (pos + i, pos + i + wrong.len());
        let inside = low[..a].ends_with(char::is_alphanumeric)
            || low[b..].starts_with(char::is_alphanumeric);
        out += &text[pos..a];
        out += if inside { &text[a..b] } else { right };
        pos = b;
    }
    out + &text[pos..]
}

fn fix_with(note: &str, heard: &str) -> String {
    let mut text = heard.to_owned();
    for (right, wrong) in vocabulary(note) {
        for w in wrong {
            text = replace_word(&text, &w, &right);
        }
    }
    text
}

/// Corrects the mistakes listed in the vocabulary.
pub fn fix(heard: &str) -> String {
    fix_with(&load(MEMORY).unwrap_or_default(), heard)
}

/// Everything the model should know before it starts.
pub fn context() -> String {
    let clip = |s: String, n: usize| s.chars().take(n).collect::<String>();
    let memory = clip(load(MEMORY).unwrap_or_default(), 6000);
    let history = load(HISTORY).unwrap_or_default();
    let lines: Vec<_> = history.lines().filter(|l| l.starts_with("- ")).collect();
    let last = lines[lines.len().saturating_sub(5)..].join("\n");
    format!(
        "Memori tentang user:\n{memory}\n\nTugas terakhir, paling baru di bawah:\n{}",
        clip(last, 3000)
    )
}

pub fn log_task(command: &str, outcome: &str) {
    let _lock = LOCK.lock().unwrap();
    let r = load(HISTORY).and_then(|old| {
        let mut lines: Vec<_> = old.lines().filter(|l| l.starts_with("- ")).collect();
        let new = format!(
            "- {} | {} | {}",
            remind::now(),
            one_line(command),
            one_line(outcome)
        );
        lines.push(&new);
        let keep = lines[lines.len().saturating_sub(KEEP_HISTORY)..].join("\n");
        save(HISTORY, &format!("# Riwayat Jhon\n\n{keep}\n"))
    });
    if let Err(e) = r {
        eprintln!("history: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "# Memori\n\n## Tentang Joan\n- GitHub: joanpurbaa\n\n## Kosakata\n- Joan (sering terdengar: juan, jo an)\n- Laung\n";

    #[test]
    fn hearing_is_corrected_on_whole_words() {
        assert_eq!(
            fix_with(NOTE, "buka repo Juan purba"),
            "buka repo Joan purba"
        );
        assert_eq!(fix_with(NOTE, "cek juan-purba.id"), "cek Joan-purba.id");
        assert_eq!(fix_with(NOTE, "Juanda itu bandara"), "Juanda itu bandara");
    }

    #[test]
    fn facts_go_to_their_section() {
        let n = insert(NOTE, FACTS, "Kuliah sambil lomba", "").unwrap();
        assert_eq!(section(&n, FACTS).count(), 2);
        assert_eq!(section(&n, WORDS).count(), 2);
        assert_eq!(insert(NOTE, FACTS, "github: JOANPURBAA", ""), None);
        let n = insert(NOTE, FACTS, "GitHub: joan-baru", "GitHub: joanpurbaa").unwrap();
        assert_eq!(
            section(&n, FACTS).collect::<Vec<_>>(),
            ["GitHub: joan-baru"]
        );
        let n = insert("# Memori\n", WORDS, "Sigap", "").unwrap();
        assert_eq!(section(&n, WORDS).collect::<Vec<_>>(), ["Sigap"]);
    }

    #[test]
    fn secrets_are_refused() {
        assert!(secret("Password GitHub gua abc"));
        assert!(secret("PIN: 1234"));
        assert!(!secret("Suka spinning dan kopi"));
    }
}
