//! The desktop's settings that the decorations follow: its color scheme, the title bar font and
//! the buttons' layout.
//!
//! Reading them starts helper processes (`dbus-send`, `gsettings` and, for the font file,
//! `fc-match`) and waits for them, which takes milliseconds. [`DesktopSettings::read`] does it
//! once, so that every frame can be built from the same reading without starting a process
//! ([`AdwaitaFrame::with_settings`](crate::AdwaitaFrame::with_settings)), and a newer reading can be
//! handed to the frames that exist ([`AdwaitaFrame::set_settings`](crate::AdwaitaFrame::set_settings)).

use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(any(
    feature = "crossfont",
    feature = "cosmic-text",
    feature = "skrifa",
    feature = "ab_glyph"
))]
use crate::title::font_preference::FontPreference;

/// How long the settings portal may take to answer a first read, in milliseconds.
const FIRST_REPLY_TIMEOUT_MS: u32 = 100;
/// How long the settings portal may take to answer a read of a field that a read before could not
/// get, in milliseconds.
const RETRY_REPLY_TIMEOUT_MS: u32 = 1000;
/// How long one read may take as a whole. Past it, a helper that has not finished is killed.
/// `fc-match` can take seconds when it rebuilds a stale font cache.
const READ_DEADLINE: Duration = Duration::from_secs(5);
/// The most output kept from a helper.
const OUTPUT_LIMIT: u64 = 64 * 1024;

/// The title bar font, as the desktop names it.
#[derive(Debug, Clone, PartialEq)]
pub struct TitleFont {
    /// The font family, such as `Cantarell`.
    pub family: String,
    /// The style, such as `Bold`, if the desktop names one.
    pub style: Option<String>,
    /// The size in points.
    pub size_pt: f32,
}

/// The desktop's settings that the decorations follow.
///
/// A reading is cheap to clone, and can be sent to and shared between threads. Two readings are
/// equal when they hold the same values.
#[derive(Debug, Clone)]
pub struct DesktopSettings {
    values: Arc<Values>,
}

/// One setting and whether the last read of it failed in a way that another read may not.
#[derive(Debug, Clone)]
struct Field<T> {
    value: T,
    /// The last read of the setting did not get an answer (it timed out, or its helper failed),
    /// so the value is the one from before, or the default.
    owed: bool,
}

impl<T> Field<T> {
    fn answered(value: T) -> Self {
        Self { value, owed: false }
    }
}

#[derive(Debug, Clone)]
struct Values {
    prefer_dark: Field<bool>,
    button_layout: Field<Option<(String, String)>>,
    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    title_font: Field<TitleFontSource>,
}

/// The title font: the preference, and for the renderers that draw from a font file, the file
/// `fc-match` found for it.
#[cfg(any(
    feature = "crossfont",
    feature = "cosmic-text",
    feature = "skrifa",
    feature = "ab_glyph"
))]
#[derive(Debug, Clone, Default)]
pub(crate) struct TitleFontSource {
    pub(crate) preference: FontPreference,
    #[cfg(all(
        not(feature = "crossfont"),
        not(feature = "cosmic-text"),
        any(feature = "skrifa", feature = "ab_glyph")
    ))]
    pub(crate) file: Option<Arc<FontFile>>,
}

#[cfg(any(
    feature = "crossfont",
    feature = "cosmic-text",
    feature = "skrifa",
    feature = "ab_glyph"
))]
impl PartialEq for TitleFontSource {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(all(
            not(feature = "crossfont"),
            not(feature = "cosmic-text"),
            any(feature = "skrifa", feature = "ab_glyph")
        ))]
        let same_file = match (&self.file, &other.file) {
            (Some(a), Some(b)) => a.path == b.path,
            (None, None) => true,
            _ => false,
        };
        #[cfg(not(all(
            not(feature = "crossfont"),
            not(feature = "cosmic-text"),
            any(feature = "skrifa", feature = "ab_glyph")
        )))]
        let same_file = true;
        self.preference == other.preference && same_file
    }
}

/// A font file, mapped.
#[cfg(all(
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
#[derive(Debug)]
pub(crate) struct FontFile {
    path: std::path::PathBuf,
    map: memmap2::Mmap,
}

#[cfg(all(
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
impl FontFile {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.map
    }
}

impl PartialEq for DesktopSettings {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&*self.values, &*other.values);
        #[cfg(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        ))]
        let same_font = a.title_font.value == b.title_font.value;
        #[cfg(not(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        )))]
        let same_font = true;
        a.prefer_dark.value == b.prefer_dark.value
            && a.button_layout.value == b.button_layout.value
            && same_font
    }
}

impl Default for DesktopSettings {
    /// The settings a frame takes when nothing could be read: the light theme, the default button
    /// layout and the default font.
    fn default() -> Self {
        Self::from_values(Values {
            prefer_dark: Field::answered(false),
            button_layout: Field::answered(None),
            #[cfg(any(
                feature = "crossfont",
                feature = "cosmic-text",
                feature = "skrifa",
                feature = "ab_glyph"
            ))]
            title_font: Field::answered(TitleFontSource::default()),
        })
    }
}

impl DesktopSettings {
    /// Settings given by the caller, for a caller that reads the desktop itself.
    ///
    /// `button_layout` is GNOME's `button-layout` split at its colon, the buttons on the left and
    /// the buttons on the right (such as `("appmenu", "minimize,maximize,close")`). No font file is
    /// looked up for `title_font`: the renderers that draw from a font file draw with their
    /// embedded font.
    pub fn new(
        prefer_dark: bool,
        button_layout: Option<(String, String)>,
        title_font: Option<TitleFont>,
    ) -> Self {
        #[cfg(not(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        )))]
        let _ = title_font;
        Self::from_values(Values {
            prefer_dark: Field::answered(prefer_dark),
            button_layout: Field::answered(button_layout),
            #[cfg(any(
                feature = "crossfont",
                feature = "cosmic-text",
                feature = "skrifa",
                feature = "ab_glyph"
            ))]
            title_font: Field::answered(TitleFontSource {
                preference: title_font
                    .map(|font| FontPreference {
                        name: font.family,
                        style: font.style,
                        pt_size: font.size_pt,
                    })
                    .unwrap_or_default(),
                #[cfg(all(
                    not(feature = "crossfont"),
                    not(feature = "cosmic-text"),
                    any(feature = "skrifa", feature = "ab_glyph")
                ))]
                file: None,
            }),
        })
    }

    /// Read the desktop's settings.
    ///
    /// This starts helper processes and waits for them, for milliseconds and up to a few seconds,
    /// so call it once, away from the thread that dispatches the Wayland queue, and build every
    /// frame from the result. A setting that could not be read keeps its default and is marked as
    /// owed ([`DesktopSettings::needs_retry`]).
    pub fn read() -> Self {
        Self::from_values(read_values(
            &Helpers::default(),
            Fields::ALL,
            FIRST_REPLY_TIMEOUT_MS,
        ))
    }

    /// Read again only the settings that this reading owes, giving the portal longer to answer,
    /// and keep the others. A setting that could not be read again keeps its value and stays owed.
    pub fn read_owed(&self) -> Self {
        self.read_owed_with(&Helpers::default())
    }

    pub(crate) fn read_owed_with(&self, helpers: &Helpers) -> Self {
        let owed = self.owed_fields();
        if owed.is_empty() {
            return self.clone();
        }
        let newer = Self::from_values(read_values(helpers, owed, RETRY_REPLY_TIMEOUT_MS));
        self.merged_fields(&newer, owed)
    }

    /// This reading with a newer one's settings laid over it: a setting the newer reading got
    /// replaces this one's, and a setting it could not get keeps this one's value and is owed.
    pub fn merged(&self, newer: &Self) -> Self {
        self.merged_fields(newer, Fields::ALL)
    }

    fn merged_fields(&self, newer: &Self, fields: Fields) -> Self {
        fn merge<T: Clone>(old: &Field<T>, new: &Field<T>, read: bool) -> Field<T> {
            if !read {
                old.clone()
            } else if new.owed {
                Field {
                    value: old.value.clone(),
                    owed: true,
                }
            } else {
                new.clone()
            }
        }
        let (old, new) = (&*self.values, &*newer.values);
        Self::from_values(Values {
            prefer_dark: merge(&old.prefer_dark, &new.prefer_dark, fields.scheme),
            button_layout: merge(&old.button_layout, &new.button_layout, fields.layout),
            #[cfg(any(
                feature = "crossfont",
                feature = "cosmic-text",
                feature = "skrifa",
                feature = "ab_glyph"
            ))]
            title_font: merge(&old.title_font, &new.title_font, fields.font),
        })
    }

    /// Whether a setting could not be read, so that reading again ([`DesktopSettings::read_owed`])
    /// may get it.
    pub fn needs_retry(&self) -> bool {
        !self.owed_fields().is_empty()
    }

    /// Whether the desktop prefers a dark color scheme.
    pub fn prefer_dark(&self) -> bool {
        self.values.prefer_dark.value
    }

    pub(crate) fn button_layout(&self) -> Option<(String, String)> {
        self.values.button_layout.value.clone()
    }

    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    pub(crate) fn title_font(&self) -> &TitleFontSource {
        &self.values.title_font.value
    }

    /// Whether `self` and `other` name the same title font.
    pub(crate) fn same_title_font(&self, other: &Self) -> bool {
        #[cfg(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        ))]
        return self.values.title_font.value == other.values.title_font.value;
        #[cfg(not(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        )))]
        {
            let _ = other;
            true
        }
    }

    fn owed_fields(&self) -> Fields {
        let values = &*self.values;
        Fields {
            scheme: values.prefer_dark.owed,
            layout: values.button_layout.owed,
            #[cfg(any(
                feature = "crossfont",
                feature = "cosmic-text",
                feature = "skrifa",
                feature = "ab_glyph"
            ))]
            font: values.title_font.owed,
            #[cfg(not(any(
                feature = "crossfont",
                feature = "cosmic-text",
                feature = "skrifa",
                feature = "ab_glyph"
            )))]
            font: false,
        }
    }

    fn from_values(values: Values) -> Self {
        Self {
            values: Arc::new(values),
        }
    }

    /// The settings a frame reads when it is made with [`AdwaitaFrame::new`]: the title font and
    /// the button layout, not the color scheme, which is the frame config's.
    ///
    /// [`AdwaitaFrame::new`]: crate::AdwaitaFrame::new
    pub(crate) fn read_frame_parts() -> Self {
        Self::from_values(read_values(
            &Helpers::default(),
            Fields {
                scheme: false,
                layout: true,
                font: true,
            },
            FIRST_REPLY_TIMEOUT_MS,
        ))
    }

    /// Read the color scheme alone.
    pub(crate) fn read_prefer_dark() -> bool {
        read_values(
            &Helpers::default(),
            Fields {
                scheme: true,
                layout: false,
                font: false,
            },
            FIRST_REPLY_TIMEOUT_MS,
        )
        .prefer_dark
        .value
    }

    #[cfg(test)]
    pub(crate) fn read_with(helpers: &Helpers) -> Self {
        Self::from_values(read_values(helpers, Fields::ALL, FIRST_REPLY_TIMEOUT_MS))
    }

    #[cfg(test)]
    pub(crate) fn owed(&self) -> (bool, bool, bool) {
        let owed = self.owed_fields();
        (owed.scheme, owed.layout, owed.font)
    }
}

/// Which settings a read reads.
#[derive(Debug, Clone, Copy)]
struct Fields {
    scheme: bool,
    layout: bool,
    font: bool,
}

impl Fields {
    const ALL: Self = Self {
        scheme: true,
        layout: true,
        font: true,
    };

    fn is_empty(self) -> bool {
        !(self.scheme || self.layout || self.font)
    }
}

/// The helper programs a read starts, and how long it may take.
#[derive(Debug, Clone)]
pub(crate) struct Helpers {
    pub(crate) dbus_send: OsString,
    #[cfg_attr(
        not(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        )),
        allow(dead_code, reason = "only a build with a title reads the title font")
    )]
    pub(crate) gsettings: OsString,
    #[cfg_attr(
        not(all(
            not(feature = "crossfont"),
            not(feature = "cosmic-text"),
            any(feature = "skrifa", feature = "ab_glyph")
        )),
        allow(
            dead_code,
            reason = "only the renderers that draw from a font file match one"
        )
    )]
    pub(crate) fc_match: OsString,
    pub(crate) deadline: Duration,
}

impl Default for Helpers {
    fn default() -> Self {
        Self {
            dbus_send: "dbus-send".into(),
            gsettings: "gsettings".into(),
            fc_match: "fc-match".into(),
            deadline: READ_DEADLINE,
        }
    }
}

/// What reading one setting gave.
enum Answer<T> {
    /// A value, or the desktop's answer that it has none (no portal, no such setting, a helper
    /// that is not installed), read as the default.
    Value(T),
    /// No answer: a timeout, a helper that failed or was killed, a reply that could not be read.
    None,
}

impl<T> Answer<T> {
    fn into_field(self, old: impl FnOnce() -> T) -> Field<T> {
        match self {
            Answer::Value(value) => Field::answered(value),
            Answer::None => Field {
                value: old(),
                owed: true,
            },
        }
    }
}

fn read_values(helpers: &Helpers, fields: Fields, reply_timeout_ms: u32) -> Values {
    let deadline = Instant::now() + helpers.deadline;
    // The independent helpers run at the same time; `fc-match` needs `gsettings`' answer.
    let scheme = fields.scheme.then(|| {
        Running::start(
            &helpers.dbus_send,
            &portal_read_args(
                reply_timeout_ms,
                "org.freedesktop.appearance",
                "color-scheme",
            ),
        )
    });
    let layout = fields.layout.then(|| {
        Running::start(
            &helpers.dbus_send,
            &portal_read_args(
                reply_timeout_ms,
                "org.gnome.desktop.wm.preferences",
                "button-layout",
            ),
        )
    });
    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    let font_name = fields.font.then(|| {
        Running::start_in_english(
            &helpers.gsettings,
            &[
                "get".into(),
                "org.gnome.desktop.wm.preferences".into(),
                "titlebar-font".into(),
            ],
        )
    });

    // `gsettings` first, so that `fc-match` runs while the portal is still answering.
    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    let font =
        font_name.map(|running| PendingFont::start(helpers, running.finish(deadline), deadline));
    let prefer_dark = match scheme {
        Some(running) => {
            portal_answer(running.finish(deadline), parse_color_scheme).into_field(|| false)
        }
        None => Field::answered(false),
    };
    let button_layout = match layout {
        Some(running) => portal_answer(running.finish(deadline), |reply| {
            Some(Some(parse_button_layout(reply)))
        })
        .into_field(|| None),
        None => Field::answered(None),
    };
    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    let title_font = match font {
        Some(font) => font.finish(deadline).into_field(Default::default),
        None => Field::answered(TitleFontSource::default()),
    };

    Values {
        prefer_dark,
        button_layout,
        #[cfg(any(
            feature = "crossfont",
            feature = "cosmic-text",
            feature = "skrifa",
            feature = "ab_glyph"
        ))]
        title_font,
    }
}

/// The title font: the preference from `gsettings`' output and, for the renderers that draw from a
/// font file, the file `fc-match` finds for it. Either helper failing leaves the whole font
/// unanswered, so a new preference is never paired with an old file.
#[cfg(any(
    feature = "crossfont",
    feature = "cosmic-text",
    feature = "skrifa",
    feature = "ab_glyph"
))]
enum PendingFont {
    Done(Answer<TitleFontSource>),
    /// `fc-match` is looking for the preference's file, which is then opened and mapped, on a
    /// thread of their own: the font's work runs beside the portal's helpers, and a file system
    /// that stalls holds that thread, not the read.
    #[cfg(all(
        not(feature = "crossfont"),
        not(feature = "cosmic-text"),
        any(feature = "skrifa", feature = "ab_glyph")
    ))]
    Matching {
        preference: FontPreference,
        /// The file, mapped (`None` for the embedded font), or no answer.
        file: mpsc::Receiver<Answer<Option<Arc<FontFile>>>>,
    },
}

#[cfg(any(
    feature = "crossfont",
    feature = "cosmic-text",
    feature = "skrifa",
    feature = "ab_glyph"
))]
impl PendingFont {
    /// Read the preference from `gsettings`' outcome and start matching its file, if the renderer
    /// draws from one, to end by `deadline`.
    fn start(helpers: &Helpers, name: Outcome, deadline: Instant) -> Self {
        let preference = match name {
            // Outputs something like `'Cantarell Bold 12'`; an output that names no font is no
            // answer.
            Outcome::Exited {
                success: true,
                stdout,
                ..
            } => match FontPreference::from_name_style_size(
                stdout
                    .trim()
                    .trim_end_matches('\'')
                    .trim_start_matches('\''),
            ) {
                Some(preference) => preference,
                None => return PendingFont::Done(Answer::None),
            },
            // No schema or key on this desktop, or no `gsettings`: the default font.
            Outcome::Exited { stderr, .. }
                if ["No such schema", "No such key", "No schemas installed"]
                    .iter()
                    .any(|error| stderr.contains(error)) =>
            {
                FontPreference::default()
            }
            Outcome::NotFound => FontPreference::default(),
            Outcome::Exited { .. } | Outcome::Failed => return PendingFont::Done(Answer::None),
        };
        #[cfg(all(
            not(feature = "crossfont"),
            not(feature = "cosmic-text"),
            any(feature = "skrifa", feature = "ab_glyph")
        ))]
        {
            let mut pattern = preference.name.clone();
            if let Some(style) = &preference.style {
                pattern.push(':');
                pattern.push_str(style);
            }
            let fc_match = helpers.fc_match.clone();
            let (sender, file) = mpsc::channel();
            // `fc-match` starts on the font's thread, so a thread that cannot be started leaves no
            // child behind.
            let matching = spawn_font_thread(move || {
                let running =
                    Running::start(&fc_match, &["-f".into(), "%{file}".into(), pattern.into()]);
                let file = match running.finish(deadline) {
                    Outcome::Exited {
                        success: true,
                        stdout,
                        ..
                    } => Answer::Value(map_font_file(stdout.trim())),
                    // No `fontconfig`: the embedded font.
                    Outcome::NotFound => Answer::Value(None),
                    Outcome::Exited { .. } | Outcome::Failed => Answer::None,
                };
                let _ = sender.send(file);
            });
            match matching {
                Ok(_) => PendingFont::Matching { preference, file },
                Err(_) => PendingFont::Done(Answer::None),
            }
        }
        #[cfg(not(all(
            not(feature = "crossfont"),
            not(feature = "cosmic-text"),
            any(feature = "skrifa", feature = "ab_glyph")
        )))]
        {
            let _ = (helpers, deadline);
            PendingFont::Done(Answer::Value(TitleFontSource { preference }))
        }
    }

    /// The font, once its file is matched and mapped, or no answer if that has not ended by
    /// `deadline`.
    fn finish(self, deadline: Instant) -> Answer<TitleFontSource> {
        #[cfg(not(all(
            not(feature = "crossfont"),
            not(feature = "cosmic-text"),
            any(feature = "skrifa", feature = "ab_glyph")
        )))]
        let _ = deadline;
        match self {
            PendingFont::Done(answer) => answer,
            #[cfg(all(
                not(feature = "crossfont"),
                not(feature = "cosmic-text"),
                any(feature = "skrifa", feature = "ab_glyph")
            ))]
            PendingFont::Matching { preference, file } => {
                match file.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Answer::Value(file)) => Answer::Value(TitleFontSource { preference, file }),
                    Ok(Answer::None) | Err(_) => Answer::None,
                }
            }
        }
    }
}

/// Start the thread that matches and maps the title font's file.
#[cfg(all(
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
fn spawn_font_thread(work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    #[cfg(test)]
    if REFUSE_FONT_THREAD.with(|refuse| refuse.replace(false)) {
        return Err(std::io::Error::other("refused for the test"));
    }
    thread::Builder::new()
        .name("sctk-adwaita-font".into())
        .spawn(work)
        .map(drop)
}

#[cfg(all(
    test,
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
thread_local! {
    /// Set by a test of a font thread that cannot be started: the next one on this thread is
    /// refused.
    pub(crate) static REFUSE_FONT_THREAD: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The font file at `path`, mapped, or `None` when it cannot be opened or mapped: the embedded
/// font is drawn then.
#[cfg(all(
    not(feature = "crossfont"),
    not(feature = "cosmic-text"),
    any(feature = "skrifa", feature = "ab_glyph")
))]
fn map_font_file(path: &str) -> Option<Arc<FontFile>> {
    let file = std::fs::File::open(path).ok()?;
    // Safety: system font files are not expected to be changed while they are in use.
    let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    Some(Arc::new(FontFile {
        path: path.into(),
        map,
    }))
}

/// The arguments of `dbus-send` that read `key` of `namespace` from the settings portal.
fn portal_read_args(reply_timeout_ms: u32, namespace: &str, key: &str) -> Vec<OsString> {
    vec![
        format!("--reply-timeout={reply_timeout_ms}").into(),
        "--print-reply=literal".into(),
        "--dest=org.freedesktop.portal.Desktop".into(),
        "/org/freedesktop/portal/desktop".into(),
        "org.freedesktop.portal.Settings.Read".into(),
        format!("string:{namespace}").into(),
        format!("string:{key}").into(),
    ]
}

/// The setting `parse` reads from a settings portal reply, or the default for an answer that
/// there is none. A reply `parse` cannot read is no answer.
fn portal_answer<T: Default>(outcome: Outcome, parse: impl FnOnce(&str) -> Option<T>) -> Answer<T> {
    match outcome {
        Outcome::Exited {
            success: true,
            stdout,
            ..
        } => {
            if stdout.trim().is_empty() {
                log::error!("XDG Settings Portal did not return a response in time");
                return Answer::None;
            }
            match parse(&stdout) {
                Some(value) => Answer::Value(value),
                None => {
                    log::warn!("unexpected XDG Settings Portal reply: {}", stdout.trim());
                    Answer::None
                }
            }
        }
        Outcome::Exited { stderr, .. } if portal_has_no_answer(&stderr) => {
            Answer::Value(T::default())
        }
        Outcome::NotFound => Answer::Value(T::default()),
        Outcome::Exited { .. } | Outcome::Failed => Answer::None,
    }
}

/// Whether `dbus-send`'s error says that the portal or the setting does not exist, or that there
/// is no session bus: an answer, unlike a timeout.
fn portal_has_no_answer(stderr: &str) -> bool {
    [
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.UnknownMethod",
        "org.freedesktop.DBus.Error.UnknownObject",
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.portal.Error.NotFound",
        "Failed to open connection",
        "Unable to autolaunch",
    ]
    .iter()
    .any(|error| stderr.contains(error))
}

/// Whether a settings portal reply for `color-scheme` prefers dark (`uint32 1`; 0 is no
/// preference, 2 light), or `None` for a reply that holds no `uint32`.
pub(crate) fn parse_color_scheme(reply: &str) -> Option<bool> {
    let (_, value) = reply.trim().rsplit_once("uint32 ")?;
    value.trim().parse::<u32>().ok().map(|scheme| scheme == 1)
}

/// The button layout from a settings portal reply, split as GTK 3's header bar splits the layout
/// (`_gtk_header_bar_update_window_buttons`: `g_strsplit (layout, ":", 2)`, the first part the
/// left side and the second the right): a layout with no colon has only a left side, and an empty
/// one neither, so every layout the setting holds is an answer.
pub(crate) fn parse_button_layout(reply: &str) -> (String, String) {
    // The last word of `dbus-send`'s literal reply: the layout.
    let layout = reply.rsplit(' ').next().unwrap_or_default().trim();
    let (left, right) = layout.split_once(':').unwrap_or((layout, ""));
    (left.trim().to_string(), right.trim().to_string())
}

/// How a helper ended.
enum Outcome {
    Exited {
        success: bool,
        stdout: String,
        stderr: String,
    },
    /// The helper is not installed.
    NotFound,
    /// The helper could not be started, was killed at the deadline, or its output did not come.
    Failed,
}

/// A started helper.
enum Running {
    Started {
        child: Child,
        stdout: mpsc::Receiver<Vec<u8>>,
        stderr: mpsc::Receiver<Vec<u8>>,
    },
    NotFound,
    Failed,
}

impl Running {
    fn start(program: &OsString, args: &[OsString]) -> Self {
        Self::spawn(program, Command::new(program).args(args))
    }

    /// Start a helper that translates its errors where what they say decides whether there is an
    /// answer. What it writes stays UTF-8.
    #[cfg(any(
        feature = "crossfont",
        feature = "cosmic-text",
        feature = "skrifa",
        feature = "ab_glyph"
    ))]
    fn start_in_english(program: &OsString, args: &[OsString]) -> Self {
        Self::spawn(
            program,
            Command::new(program)
                .args(args)
                .env("LC_ALL", "C.UTF-8")
                .env_remove("LANGUAGE"),
        )
    }

    fn spawn(program: &OsString, command: &mut Command) -> Self {
        let spawned = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) if err.kind() == ErrorKind::NotFound => return Running::NotFound,
            Err(err) => {
                log::warn!("could not start {program:?}: {err}");
                return Running::Failed;
            }
        };
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Running::Failed;
        };
        Running::Started {
            child,
            stdout: drain(stdout),
            stderr: drain(stderr),
        }
    }

    /// Wait for the helper until `deadline`, killing it past that.
    fn finish(self, deadline: Instant) -> Outcome {
        let Running::Started {
            mut child,
            stdout,
            stderr,
        } = self
        else {
            return match self {
                Running::NotFound => Outcome::NotFound,
                _ => Outcome::Failed,
            };
        };
        let mut pause = Duration::from_micros(250);
        let success = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        log::warn!("a settings helper did not finish in time and was killed");
                        let _ = child.kill();
                        let _ = child.wait();
                        return Outcome::Failed;
                    }
                    thread::sleep(pause.min(deadline - now));
                    pause = (pause * 2).min(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Outcome::Failed;
                }
            }
        };
        // A process the helper started may still hold its output open: wait for the output no
        // longer than the deadline, and leave its reader behind if it does not come.
        let collect = |output: mpsc::Receiver<Vec<u8>>| {
            let left = deadline.saturating_duration_since(Instant::now());
            output
                .recv_timeout(left)
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        };
        match (collect(stdout), collect(stderr)) {
            (Some(stdout), Some(stderr)) => Outcome::Exited {
                success,
                stdout,
                stderr,
            },
            _ => Outcome::Failed,
        }
    }
}

/// Read `pipe` to its end (or the output limit) on a thread of its own, and send what was read.
fn drain(pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("sctk-adwaita-settings".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.take(OUTPUT_LIMIT).read_to_end(&mut bytes);
            let _ = sender.send(bytes);
        });
    if let Err(err) = spawned {
        log::warn!("could not start a thread to read a settings helper's output: {err}");
    }
    receiver
}

#[cfg(test)]
#[path = "settings/tests.rs"]
mod tests;
