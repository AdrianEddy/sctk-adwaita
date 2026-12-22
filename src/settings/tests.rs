//! Reading the desktop's settings through stand-in helper programs: shell scripts whose output,
//! exit status and delay each test chooses.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use super::{DesktopSettings, Helpers};

/// Held for writing while a stand-in helper is written, and for reading while helpers run: a
/// process started from another test thread while a script is still open for writing keeps it
/// open until it execs, and running the script meanwhile fails with "text file busy".
static SCRIPTS: RwLock<()> = RwLock::new(());

fn read(helpers: &Helpers) -> DesktopSettings {
    let _running = SCRIPTS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    DesktopSettings::read_with(helpers)
}

fn read_owed(reading: &DesktopSettings, helpers: &Helpers) -> DesktopSettings {
    let _running = SCRIPTS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reading.read_owed_with(helpers)
}

/// A directory of stand-in helpers, removed when dropped.
struct Stand {
    dir: PathBuf,
}

impl Stand {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sctk-adwaita-settings-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    /// Write the helper `name` as a shell script with `body`.
    fn helper(&self, name: &str, body: &str) -> PathBuf {
        let _writing = SCRIPTS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = self.dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The file each helper appends its name and arguments to, one line a run.
    fn log(&self) -> PathBuf {
        self.dir.join("runs.log")
    }

    fn runs(&self) -> Vec<String> {
        fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn helpers(&self, dbus_send: &Path, gsettings: &Path, fc_match: &Path) -> Helpers {
        Helpers {
            dbus_send: dbus_send.into(),
            gsettings: gsettings.into(),
            fc_match: fc_match.into(),
            deadline: Duration::from_secs(5),
        }
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A `dbus-send` that answers the color scheme with `scheme` and the button layout with `layout`,
/// in `dbus-send --print-reply=literal`'s form.
fn answering_dbus_send(stand: &Stand, scheme: u32, layout: &str) -> PathBuf {
    let log = stand.log();
    stand.helper(
        "dbus-send",
        &format!(
            r#"echo "dbus-send $*" >> "{log}"
case "$*" in
  *color-scheme*) echo "   variant       variant          uint32 {scheme}" ;;
  *button-layout*) echo "   variant       variant          {layout}" ;;
esac"#,
            log = log.display()
        ),
    )
}

fn answering_gsettings(stand: &Stand, font: &str) -> PathBuf {
    let log = stand.log();
    stand.helper(
        "gsettings",
        &format!(
            r#"echo "gsettings $*" >> "{log}"
echo "'{font}'""#,
            log = log.display()
        ),
    )
}

/// The font file the crate embeds, which a stand-in `fc-match` names.
fn a_font_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/title/Cantarell-Regular.ttf")
}

fn answering_fc_match(stand: &Stand, file: &Path) -> PathBuf {
    let log = stand.log();
    stand.helper(
        "fc-match",
        &format!(
            r#"echo "fc-match $*" >> "{log}"
printf '%s' "{file}""#,
            log = log.display(),
            file = file.display()
        ),
    )
}

fn failing(stand: &Stand, name: &str, stderr: &str) -> PathBuf {
    let log = stand.log();
    stand.helper(
        name,
        &format!(
            r#"echo "{name} $*" >> "{log}"
echo "{stderr}" >&2
exit 1"#,
            log = log.display()
        ),
    )
}

#[test]
fn a_reading_holds_what_the_helpers_answered() {
    let stand = Stand::new();
    let helpers = stand.helpers(
        &answering_dbus_send(&stand, 1, "appmenu:minimize,maximize,close"),
        &answering_gsettings(&stand, "Cantarell Bold 11"),
        &answering_fc_match(&stand, &a_font_file()),
    );
    let reading = read(&helpers);
    assert!(reading.prefer_dark());
    assert_eq!(
        reading.button_layout(),
        Some(("appmenu".into(), "minimize,maximize,close".into()))
    );
    assert!(!reading.needs_retry());
    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    {
        let font = reading.title_font();
        assert_eq!(font.preference.name, "Cantarell");
        assert_eq!(font.preference.style.as_deref(), Some("Bold"));
        assert_eq!(font.preference.pt_size, 11.0);
    }
    #[cfg(all(
        not(feature = "crossfont"),
        not(feature = "cosmic-text"),
        any(feature = "skrifa", feature = "ab_glyph")
    ))]
    {
        let file = reading
            .title_font()
            .file
            .as_ref()
            .expect("the matched file");
        assert_eq!(file.bytes(), fs::read(a_font_file()).unwrap());
        // fc-match is asked for the family and style gsettings named.
        assert!(stand
            .runs()
            .iter()
            .any(|run| run.ends_with("Cantarell:Bold")));
    }
}

#[test]
fn a_timed_out_portal_leaves_its_settings_owed_and_a_merge_keeps_the_old_values() {
    let stand = Stand::new();
    let font = answering_gsettings(&stand, "Cantarell 10");
    let fc_match = answering_fc_match(&stand, &a_font_file());
    let dark = read(&stand.helpers(&answering_dbus_send(&stand, 1, ":close"), &font, &fc_match));
    assert!(dark.prefer_dark() && !dark.needs_retry());

    let timing_out = failing(
        &stand,
        "dbus-send-timeout",
        "Error org.freedesktop.DBus.Error.NoReply: Did not receive a reply",
    );
    let failed = read(&stand.helpers(&timing_out, &font, &fc_match));
    assert_eq!(failed.owed(), (true, true, false));
    assert!(
        !failed.prefer_dark(),
        "an unanswered setting reads as its default"
    );

    let merged = dark.merged(&failed);
    assert!(
        merged.prefer_dark(),
        "a failed read keeps the value it could not get"
    );
    assert_eq!(
        merged.button_layout(),
        Some((String::new(), "close".into()))
    );
    assert!(merged.needs_retry());
}

#[test]
fn no_portal_no_schema_and_no_helper_are_answers() {
    let stand = Stand::new();
    let no_portal = failing(
        &stand,
        "dbus-send",
        "Error org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable",
    );
    for no_schema in [
        "No such schema \u{201c}org.gnome.desktop.wm.preferences\u{201d}",
        "No schemas installed",
    ] {
        let no_schema = failing(&stand, "gsettings", no_schema);
        let reading = read(&stand.helpers(
            &no_portal,
            &no_schema,
            &answering_fc_match(&stand, &a_font_file()),
        ));
        assert_eq!(reading.owed(), (false, false, false));
        assert!(!reading.prefer_dark());
        assert_eq!(reading.button_layout(), None);
    }

    let missing = stand.dir.join("not-installed");
    let reading = read(&stand.helpers(&missing, &missing, &missing));
    assert_eq!(reading.owed(), (false, false, false));
    assert_eq!(reading, DesktopSettings::default());
}

/// Set in the process that the next test runs itself in, with the locale of a Japanese desktop.
const IN_JAPANESE: &str = "SCTK_ADWAITA_TEST_IN_JAPANESE";

/// `gsettings` runs in English, whose errors are told apart, and `fc-match` in the user's locale,
/// which decides what a generic family is.
///
/// Bites: either of the two variables left to `gsettings`, or changed for `fc-match`.
#[test]
fn only_the_schema_tool_is_asked_in_english() {
    if std::env::var_os(IN_JAPANESE).is_none() {
        let name = "settings::tests::only_the_schema_tool_is_asked_in_english";
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(IN_JAPANESE, "1")
            .env("LC_ALL", "ja_JP.UTF-8")
            .env("LANGUAGE", "ja")
            .output()
            .unwrap();
        // A name that no test has succeeds as well.
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}"
        );
        return;
    }
    let stand = Stand::new();
    let gsettings = stand.helper(
        "gsettings",
        r#"if [ "$LC_ALL" = C.UTF-8 ] && [ -z "${LANGUAGE+set}" ]; then echo "No such schema" >&2; fi
exit 1"#,
    );
    let fc_match = stand.helper(
        "fc-match",
        &format!(
            r#"[ "$LC_ALL" = ja_JP.UTF-8 ] && [ "$LANGUAGE" = ja ] && printf '%s' "{}""#,
            a_font_file().display()
        ),
    );
    let dbus_send = answering_dbus_send(&stand, 1, "close:");
    let reading = read(&stand.helpers(&dbus_send, &gsettings, &fc_match));
    assert_eq!(reading.owed(), (false, false, false));
}

#[test]
fn a_helper_past_the_deadline_is_killed_and_the_read_ends() {
    let stand = Stand::new();
    let stalled = stand.helper("dbus-send", "sleep 30\necho '   variant  uint32 1'");
    let mut helpers = stand.helpers(
        &stalled,
        &answering_gsettings(&stand, "Cantarell 10"),
        &answering_fc_match(&stand, &a_font_file()),
    );
    helpers.deadline = Duration::from_millis(400);
    let start = Instant::now();
    let reading = read(&helpers);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(3), "the read took {took:?}");
    assert_eq!(reading.owed(), (true, true, false));
}

#[test]
fn output_held_open_by_another_process_does_not_hold_the_read() {
    let stand = Stand::new();
    // The helper answers and exits, leaving a process that keeps its output open.
    let leaky = stand.helper("dbus-send", "sleep 30 &\necho '   variant  uint32 1'");
    let mut helpers = stand.helpers(
        &leaky,
        &answering_gsettings(&stand, "Cantarell 10"),
        &answering_fc_match(&stand, &a_font_file()),
    );
    helpers.deadline = Duration::from_millis(400);
    let start = Instant::now();
    let reading = read(&helpers);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(3), "the read took {took:?}");
    assert_eq!(reading.owed(), (true, true, false));
}

#[test]
fn a_slow_portal_is_owed_at_first_and_answers_a_retry() {
    let stand = Stand::new();
    // A portal that needs more than the first read's 100 ms reply timeout.
    let log = stand.log();
    let slow = stand.helper(
        "dbus-send",
        &format!(
            r#"echo "dbus-send $*" >> "{log}"
case "$1" in
  --reply-timeout=100) echo "Error org.freedesktop.DBus.Error.NoReply: Timeout" >&2; exit 1 ;;
esac
case "$*" in
  *color-scheme*) echo "   variant       variant          uint32 1" ;;
  *button-layout*) echo "   variant       variant          close:" ;;
esac"#,
            log = log.display()
        ),
    );
    let helpers = stand.helpers(
        &slow,
        &answering_gsettings(&stand, "Cantarell 10"),
        &answering_fc_match(&stand, &a_font_file()),
    );
    let first = read(&helpers);
    assert_eq!(first.owed(), (true, true, false));
    let runs_before = stand.runs().len();

    let retried = read_owed(&first, &helpers);
    assert_eq!(retried.owed(), (false, false, false));
    assert!(retried.prefer_dark());
    assert_eq!(
        retried.button_layout(),
        Some(("close".into(), String::new()))
    );
    // Only the owed settings were read again, with the longer timeout.
    let retry_runs = stand.runs()[runs_before..].to_vec();
    assert_eq!(retry_runs.len(), 2, "{retry_runs:?}");
    assert!(retry_runs
        .iter()
        .all(|run| run.starts_with("dbus-send --reply-timeout=1000")));
}

#[test]
fn a_failed_match_after_a_new_preference_keeps_the_old_font() {
    let stand = Stand::new();
    let dbus = answering_dbus_send(&stand, 0, ":close");
    let fc_match = answering_fc_match(&stand, &a_font_file());
    let before = read(&stand.helpers(
        &dbus,
        &answering_gsettings(&stand, "Cantarell 10"),
        &fc_match,
    ));
    let failing_match = failing(&stand, "fc-match-failing", "Fontconfig error");
    let newer = read(&stand.helpers(
        &dbus,
        &stand.helper("gsettings-new", "echo \"'Other Sans Bold 14'\""),
        &failing_match,
    ));
    #[cfg(all(
        not(feature = "crossfont"),
        not(feature = "cosmic-text"),
        any(feature = "skrifa", feature = "ab_glyph")
    ))]
    {
        assert_eq!(newer.owed(), (false, false, true));
        let merged = before.merged(&newer);
        assert!(
            merged.same_title_font(&before),
            "the old preference with its file"
        );
        assert!(merged.needs_retry());
    }
    #[cfg(not(all(
        not(feature = "crossfont"),
        not(feature = "cosmic-text"),
        any(feature = "skrifa", feature = "ab_glyph")
    )))]
    {
        // Without a font file to match, the preference alone is the font.
        let _ = (before, newer);
    }
}

#[test]
fn readings_are_equal_by_their_values() {
    let one = DesktopSettings::new(true, Some((String::new(), "close".into())), None);
    let two = DesktopSettings::new(true, Some((String::new(), "close".into())), None);
    assert_eq!(one, two);
    assert_ne!(
        one,
        DesktopSettings::new(false, Some((String::new(), "close".into())), None)
    );
    assert_ne!(one, DesktopSettings::new(true, None, None));
}

#[test]
fn replies_that_cannot_be_read_are_owed() {
    let stand = Stand::new();
    let log = stand.log();
    let dbus_send = stand.helper(
        "dbus-send",
        &format!(
            r#"echo "dbus-send $*" >> "{log}"
case "$*" in
  *color-scheme*) echo "   variant       variant          string 'dark'" ;;
  *button-layout*) echo "   variant       variant          close" ;;
esac"#,
            log = log.display()
        ),
    );
    let reading = read(&stand.helpers(
        &dbus_send,
        &answering_gsettings(&stand, ""),
        &answering_fc_match(&stand, &a_font_file()),
    ));
    let font_read = cfg!(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ));
    // A colour scheme with no `uint32` is no answer; a layout is always one (see the next test).
    assert_eq!(reading.owed(), (true, false, font_read));
}

#[cfg(all(
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
#[test]
fn a_font_file_that_does_not_open_by_the_deadline_leaves_the_font_owed() {
    let stand = Stand::new();
    // Opening a pipe for reading waits for a writer: a file system that stalls.
    let pipe = stand.dir.join("stalled.ttf");
    {
        // A process started while another test writes a script holds the script open (see
        // `SCRIPTS`).
        let _running = SCRIPTS
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success());
    }
    let mut helpers = stand.helpers(
        &answering_dbus_send(&stand, 1, ":close"),
        &answering_gsettings(&stand, "Cantarell 10"),
        &answering_fc_match(&stand, &pipe),
    );
    helpers.deadline = Duration::from_secs(1);
    let started = Instant::now();
    let reading = read(&helpers);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the read ended at its deadline"
    );
    assert_eq!(reading.owed(), (false, false, true));
    // A writer lets the opening left behind end.
    let _ = fs::OpenOptions::new().write(true).open(&pipe);
}

/// The button layout is split at its first colon as GTK 3's header bar splits it, so every layout
/// the setting can hold is an answer: no colon, only a left side; empty, no buttons on either side.
#[test]
fn a_layout_is_split_at_its_first_colon_as_gtk_splits_it() {
    for (layout, left, right) in [
        (
            "appmenu:minimize,maximize,close",
            "appmenu",
            "minimize,maximize,close",
        ),
        ("close:", "close", ""),
        (":close", "", "close"),
        ("close", "close", ""),
        ("", "", ""),
        ("menu:close:minimize", "menu", "close:minimize"),
    ] {
        let stand = Stand::new();
        let reading = read(&stand.helpers(
            &answering_dbus_send(&stand, 0, layout),
            &answering_gsettings(&stand, "Cantarell 10"),
            &answering_fc_match(&stand, &a_font_file()),
        ));
        assert!(!reading.owed().1, "{layout:?} is an answer");
        assert_eq!(
            reading.button_layout(),
            Some((left.into(), right.into())),
            "{layout:?}"
        );
    }
}

#[cfg(all(
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
#[test]
fn a_font_thread_that_cannot_start_leaves_the_font_owed_and_starts_no_helper() {
    let stand = Stand::new();
    let helpers = stand.helpers(
        &answering_dbus_send(&stand, 1, ":close"),
        &answering_gsettings(&stand, "Cantarell 10"),
        &answering_fc_match(&stand, &a_font_file()),
    );
    super::REFUSE_FONT_THREAD.with(|refuse| refuse.set(true));
    let reading = read(&helpers);
    assert_eq!(reading.owed(), (false, false, true));
    // A helper started would log its run within milliseconds; none may in two seconds.
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        assert!(
            !stand.runs().iter().any(|run| run.starts_with("fc-match")),
            "no fc-match is started, so none is left unreaped: {:?}",
            stand.runs()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
