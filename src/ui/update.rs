//! Updates from GitHub, like Vifte: an automatic check once a month (can be
//! turned off) and a manual one. A new release is downloaded as a ready-made
//! program (or as source and built, where there is none) and installed into
//! ~/.local with its own install.sh – no root needed.
//!
//! The check uses GitHub's public API through `curl`; nothing about the user
//! is sent.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::Value;

use super::{App, CURRENT};
use crate::config::{Config, Notified};
use crate::debuglog::debug;
use crate::i18n::{n_, tr, trf};

const REPO: &str = "Vindihaaret/linkstudio";
/// The intervals offered in Preferences, in days, in combo row order.
const INTERVALS: [(u32, &str); 3] = [(1, n_("Every day")), (7, n_("Every week")), (30, n_("Every month"))];
/// The network may not be up right after login.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
/// When the check at start-up runs, counted from start.
const START_CHECK_DELAY: Duration = Duration::from_secs(20);
/// A failed automatic check (at start-up or by interval) is tried again after these many seconds,
/// for example when the network was not up yet at login. A manual check is not retried.
const RETRY_AFTER: [u64; 3] = [120, 600, 1800];
/// How long "Later" lasts when the automatic check is off (only the start-up check is on).
const REMIND_DAYS_WITHOUT_INTERVAL: u32 = 7;
/// A start-up check is skipped when the last check is more recent than this.
const START_CHECK_MIN_GAP_SECS: i64 = 3600;
const RECHECK_EVERY: Duration = Duration::from_secs(3600);

fn now_unix() -> i64 {
    glib::DateTime::now_utc().map(|now| now.to_unix()).unwrap_or(0)
}

/// Seconds between automatic checks for a number of days (kept between a day and a year).
fn interval_secs(days: u32) -> i64 {
    i64::from(days.clamp(1, 365)) * 24 * 3600
}

/// Whether an automatic check is due.
fn auto_due(enabled: bool, days: u32, last: i64, now: i64) -> bool {
    enabled && now - last >= interval_secs(days)
}

/// Whether an automatic check should tell the user about `tag` again. The user is told about a new
/// release at once; about the same one again only once the update interval has passed (`days`, or
/// `REMIND_DAYS_WITHOUT_INTERVAL` when the automatic check is off). A missing timestamp, or one in
/// the future (the clock was changed), means tell.
fn should_remind(tag: &str, notified: Option<&Notified>, now: i64, days: Option<u32>) -> bool {
    let Some(notified) = notified else { return true };
    if notified.tag != tag {
        return true;
    }
    match notified.at {
        Some(at) if at <= now => now - at >= interval_secs(days.unwrap_or(REMIND_DAYS_WITHOUT_INTERVAL)),
        _ => true,
    }
}

/// Whether a release that was put off with "Later" is due to be mentioned again, whatever the time of
/// the last check: a check at start-up in between must not push the reminder back.
fn reminder_due(enabled: bool, days: u32, notified: Option<&Notified>, skipped: Option<&str>, now: i64) -> bool {
    enabled
        && notified.is_some_and(|n| {
            is_newer(&n.tag) && skipped != Some(n.tag.as_str()) && should_remind(&n.tag, Some(n), now, Some(days))
        })
}

/// Whether the check by interval should run now: the interval has passed, or a reminder is due.
fn interval_check_due(config: &Config, now: i64) -> bool {
    let (enabled, days) = (config.auto_update_check, config.update_check_days);
    auto_due(enabled, days, config.last_update_check, now)
        || reminder_due(enabled, days, config.update_notified.as_ref(), config.skipped_version.as_deref(), now)
}

/// Whether a waiting retry is still wanted: the user may have turned the checks off meanwhile, or
/// another check may have succeeded. `start_pending`: the check at start-up has not succeeded yet.
fn retry_wanted(config: &Config, start_pending: bool, now: i64) -> bool {
    interval_check_due(config, now)
        || (start_pending && start_due(config.update_check_on_start, config.last_update_check, now))
}

/// Counts retries of failed automatic checks.
#[derive(Default)]
struct Retries {
    done: usize,
}

impl Retries {
    /// After a failed automatic check: seconds until the next try, or `None` when all tries are used.
    fn after_failure(&mut self) -> Option<u64> {
        let delay = RETRY_AFTER.get(self.done).copied()?;
        self.done += 1;
        Some(delay)
    }

    /// After a successful check, and when a new scheduled check starts.
    fn reset(&mut self) {
        self.done = 0;
    }
}

/// Whether the start-up check should run.
fn start_due(enabled: bool, last: i64, now: i64) -> bool {
    enabled && now - last >= START_CHECK_MIN_GAP_SECS
}

/// Downloads a release and installs it with its install.sh. On x86_64 that is
/// the ready-made program the release workflow attaches, checked against its
/// checksum; elsewhere, or for a release without one, the source code is built
/// and the source and build files are deleted again afterwards.
/// Arguments: $1 = tag (e.g. v0.3.0), $2 = version (e.g. 0.3.0).
const INSTALL_SCRIPT: &str = r#"set -eu
dir="$(mktemp -d "${TMPDIR:-/tmp}/linkstudio-update-XXXXXX")"
# The build files (about 1 GB) are only needed while building, so they go too.
build="${XDG_CACHE_HOME:-$HOME/.cache}/linkstudio/build"
trap 'rm -rf "$dir" "$build"; rmdir "${build%/build}" 2>/dev/null || true' EXIT
package="linkstudio-$(uname -m)-linux.tar.gz"
base="https://github.com/Vindihaaret/linkstudio/releases/download/$1"
echo "Downloading $1 …"
if curl -fsL --max-time 300 "$base/$package" -o "$dir/package.tar.gz"; then
    curl -fsSL --max-time 60 "$base/$package.sha256" -o "$dir/package.sha256"
    expected="$(cut -d' ' -f1 "$dir/package.sha256")"
    actual="$(sha256sum "$dir/package.tar.gz" | cut -d' ' -f1)"
    if [ "$expected" != "$actual" ]; then
        echo "The download is damaged (wrong checksum)." >&2
        exit 1
    fi
    tar -xzf "$dir/package.tar.gz" -C "$dir" --no-same-owner
    if [ "$(cat "$dir/linkstudio/VERSION" 2>/dev/null)" != "$2" ]; then
        echo "The download is not Link Studio $2." >&2
        exit 1
    fi
    sh "$dir/linkstudio/install.sh"
    exit 0
fi
echo "No ready-made program for this computer; building from source …"
curl -fsSL --max-time 300 "https://github.com/Vindihaaret/linkstudio/archive/refs/tags/$1.tar.gz" -o "$dir/source.tar.gz"
tar -xzf "$dir/source.tar.gz" -C "$dir" --no-same-owner
src="$(find "$dir" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
if [ ! -f "$src/install.sh" ] || ! grep -q "^version = \"$2\"$" "$src/Cargo.toml"; then
    echo "The download is not Link Studio $2." >&2
    exit 1
fi
export CARGO_TARGET_DIR="$build"
export PATH="$HOME/.cargo/bin:$PATH"
sh "$src/install.sh"
echo "Removing build files …"
"#;

#[derive(Clone)]
pub struct Release {
    tag: String,
    version: String,
    notes: String,
    url: String,
}

thread_local! {
    /// The newest release found, for the notification's "show" action.
    static LATEST: RefCell<Option<Release>> = const { RefCell::new(None) };
    static CHECKING: Cell<bool> = const { Cell::new(false) };
    /// Who waits for the running check. Both can be set: the user may ask while an automatic check
    /// runs, and a retry may come due while a manual one does.
    static MANUAL_WAITS: Cell<bool> = const { Cell::new(false) };
    static AUTO_WAITS: Cell<bool> = const { Cell::new(false) };
    /// The check at start-up was due and no check has succeeded since.
    static START_PENDING: Cell<bool> = const { Cell::new(false) };
    static RETRIES: RefCell<Retries> = RefCell::new(Retries::default());
    /// Set while a retry is waiting, so a failed check by interval does not add a second one.
    static RETRY_WAITING: Cell<bool> = const { Cell::new(false) };
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.trim().trim_start_matches('v').split('.');
    let mut next = || -> Option<u32> {
        match parts.next() {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => p.parse().ok(),
            Some(_) => None,
            None => Some(0),
        }
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

fn is_newer(tag: &str) -> bool {
    match (parse_version(tag), parse_version(env!("CARGO_PKG_VERSION"))) {
        (Some(new), Some(current)) => new > current,
        _ => false,
    }
}

/// Updating from the app only applies to the copy install.sh put in ~/.local,
/// not to `cargo run` in a source tree.
fn is_installed() -> bool {
    let installed = glib::home_dir().join(".local/bin/linkstudio").canonicalize().ok();
    let running = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    installed.is_some() && installed == running
}

fn release_info(json: &str) -> Result<Release, String> {
    let data: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let tag = data["tag_name"].as_str().unwrap_or_default().to_owned();
    let Some((a, b, c)) = parse_version(&tag) else {
        return Err(format!("unexpected release “{tag}”"));
    };
    if data["draft"] == true || data["prerelease"] == true {
        return Err(format!("unexpected release “{tag}”"));
    }
    Ok(Release {
        version: format!("{a}.{b}.{c}"),
        notes: plain_notes(data["body"].as_str().unwrap_or_default()),
        url: data["html_url"].as_str().map(str::to_owned).unwrap_or_else(|| format!("https://github.com/{REPO}/releases")),
        tag,
    })
}

/// Release notes are Markdown; show them as readable plain text.
fn plain_notes(markdown: &str) -> String {
    let mut lines = Vec::new();
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            continue;
        }
        let line = line.trim_start_matches('#').trim_start();
        let line = line.replace("**", "").replace('`', "");
        let line = match line.trim_start().strip_prefix("- ").or_else(|| line.trim_start().strip_prefix("* ")) {
            Some(rest) => format!("• {rest}"),
            None => line,
        };
        lines.push(line);
    }
    let text = lines.join("\n").trim().to_owned();
    match text.char_indices().nth(900) {
        Some((cut, _)) => format!("{}\n…", text[..cut].rsplit_once('\n').map_or(&text[..cut], |(head, _)| head)),
        None => text,
    }
}

fn fetch_latest(done: impl FnOnce(Result<Release, String>) + 'static) {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let agent = format!("linkstudio/{}", env!("CARGO_PKG_VERSION"));
    let argv = ["curl", "-fsSL", "--max-time", "15", "-H", "Accept: application/vnd.github+json", "-A", &agent, &url];
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let process = match gio::Subprocess::newv(&argv, flags) {
        Ok(process) => process,
        Err(err) => return done(Err(err.to_string())),
    };
    let child = process.clone();
    process.communicate_utf8_async(None, None::<&gio::Cancellable>, move |result| {
        done(match result {
            Ok((Some(out), _)) if child.is_successful() => release_info(&out),
            Ok((_, err)) => Err(err.map(|e| e.trim().to_owned()).filter(|e| !e.is_empty()).unwrap_or_else(|| "no answer from GitHub".into())),
            Err(err) => Err(err.to_string()),
        });
    });
}

/// Starts the monthly background check and the notification action.
pub fn start_auto_checks(application: &adw::Application) {
    let show = gio::ActionEntry::builder("show-update")
        .activate(|_: &adw::Application, _, _| {
            let release = LATEST.with(|latest| latest.borrow().clone());
            if let (Some(app), Some(release)) = (current_app(), release) {
                app.present();
                app.show_update_dialog(release);
            }
        })
        .build();
    application.add_action_entries([show]);

    glib::timeout_add_local_once(START_CHECK_DELAY, start_tick);
    glib::timeout_add_local_once(FIRST_CHECK_DELAY, auto_tick);
}

/// The app as it is now; changing the language replaces it.
fn current_app() -> Option<Rc<App>> {
    CURRENT.with(|c| c.borrow().upgrade())
}

/// The check each time Link Studio starts, when turned on. If it fails, `retry_later` tries again.
fn start_tick() {
    let Some(app) = current_app() else { return };
    let config = app.config.borrow();
    let due = start_due(config.update_check_on_start, config.last_update_check, now_unix());
    drop(config);
    if due {
        debug!("update: check at start-up");
        START_PENDING.with(|p| p.set(true));
        scheduled_check();
    }
}

/// A new automatic check, with its own retries. While a retry is waiting, that one does the job.
fn scheduled_check() {
    if RETRY_WAITING.with(Cell::get) {
        return;
    }
    RETRIES.with(|r| r.borrow_mut().reset());
    check_for_updates(false);
}

/// After a failed automatic check: try again after the next of `RETRY_AFTER`.
fn retry_later() {
    if RETRY_WAITING.with(Cell::get) {
        return;
    }
    let Some(delay) = RETRIES.with(|r| r.borrow_mut().after_failure()) else {
        debug!("update: no more retries until the next check");
        return;
    };
    debug!("update: trying again in {delay} s");
    RETRY_WAITING.with(|w| w.set(true));
    glib::timeout_add_local_once(Duration::from_secs(delay), || {
        RETRY_WAITING.with(|w| w.set(false));
        let Some(app) = current_app() else { return };
        let wanted = retry_wanted(&app.config.borrow(), START_PENDING.with(Cell::get), now_unix());
        if wanted {
            debug!("update: retry");
            check_for_updates(false);
        } else {
            debug!("update: retry no longer needed");
        }
    });
}

fn auto_tick() {
    if let Some(app) = current_app() {
        let due = interval_check_due(&app.config.borrow(), now_unix());
        if due {
            scheduled_check();
        }
    }
    glib::timeout_add_local_once(RECHECK_EVERY, auto_tick);
}

/// Asks GitHub for the newest release. A manual check always gets an answer on screen, also when
/// another check was already running.
pub(super) fn check_for_updates(manual: bool) {
    if manual { &MANUAL_WAITS } else { &AUTO_WAITS }.with(|w| w.set(true));
    if CHECKING.with(|c| c.replace(true)) {
        debug!("update: a check is already running");
        return;
    }
    debug!("update: checking GitHub ({})", if manual { "asked for" } else { "automatic" });
    fetch_latest(|result| {
        CHECKING.with(|c| c.set(false));
        let manual = MANUAL_WAITS.with(Cell::take);
        let automatic = AUTO_WAITS.with(Cell::take);
        debug!("update: {}", match &result { Ok(release) => format!("newest is {}", release.tag), Err(err) => format!("check failed: {err}") });
        if result.is_ok() {
            RETRIES.with(|r| r.borrow_mut().reset());
            START_PENDING.with(|p| p.set(false));
        } else if automatic {
            retry_later();
        }
        if let Some(app) = current_app() {
            app.update_checked(result, manual);
        }
    });
}

impl App {
    /// Handles the answer from GitHub.
    fn update_checked(self: &Rc<Self>, result: Result<Release, String>, manual: bool) {
        let release = match result {
            Ok(release) => release,
            Err(err) => {
                if manual {
                    self.update_message(tr("Could not check for updates"), &trf("Error: {}", &[&err]));
                }
                return;
            }
        };
        let now = now_unix();
        {
            let mut config = self.config.borrow_mut();
            config.last_update_check = now;
            // Another release is the newest now, so there is nothing left to remind about.
            if config.update_notified.as_ref().is_some_and(|n| n.tag != release.tag) {
                config.update_notified = None;
            }
            config.save();
        }
        if !is_newer(&release.tag) {
            if manual {
                self.update_message(
                    tr("Link Studio is up to date"),
                    &trf("You have the newest version ({}).", &[&env!("CARGO_PKG_VERSION")]),
                );
            }
            return;
        }
        LATEST.with(|latest| *latest.borrow_mut() = Some(release.clone()));
        if !manual {
            let config = self.config.borrow();
            if config.skipped_version.as_deref() == Some(release.tag.as_str()) {
                return;
            }
            let days = config.auto_update_check.then_some(config.update_check_days);
            if !should_remind(&release.tag, config.update_notified.as_ref(), now, days) {
                debug!("update: already told about {} recently, not again yet", release.tag);
                return;
            }
        }
        // "Later" counts from here, not from when a notification is opened.
        if manual || self.window.is_visible() {
            self.remember_notified(&release.tag, Some(now));
            self.show_update_dialog(release);
        } else if let Some(application) = self.window.application() {
            self.remember_notified(&release.tag, Some(now));
            debug!("update: notification for {}", release.tag);
            let notification = gio::Notification::new(&trf("Link Studio {} is available", &[&release.version]));
            notification.set_body(Some(tr("Click to see what is new and update.")));
            notification.set_default_action("app.show-update");
            application.send_notification(Some("update"), &notification);
        }
    }

    /// Notes when the user was told about `tag`, so "Later" lasts until the next interval. Without a
    /// time, the next automatic check tells again.
    fn remember_notified(&self, tag: &str, at: Option<i64>) {
        let mut config = self.config.borrow_mut();
        config.update_notified = Some(Notified { tag: tag.to_owned(), at });
        config.save();
    }

    fn update_message(&self, heading: &str, body: &str) {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_response("ok", tr("OK"));
        dialog.present(Some(&self.window));
    }

    fn show_update_dialog(self: &Rc<Self>, release: Release) {
        debug!("update: dialog for {}", release.tag);
        let installed = is_installed();
        let mut body = trf("You have version {}.", &[&env!("CARGO_PKG_VERSION")]);
        if !installed {
            body.push_str("\n\n");
            body.push_str(tr("Link Studio runs from a source folder. Update it with “git pull” and run install.sh."));
        }
        let dialog = adw::AlertDialog::new(Some(&trf("Link Studio {} is available", &[&release.version])), Some(&body));
        if !release.notes.is_empty() {
            let notes = gtk::Label::builder()
                .label(&release.notes)
                .wrap(true)
                .xalign(0.0)
                .valign(gtk::Align::Start)
                .margin_top(10)
                .margin_bottom(10)
                .margin_start(12)
                .margin_end(12)
                .build();
            let scroll = gtk::ScrolledWindow::builder()
                .child(&notes)
                .min_content_height(120)
                .max_content_height(260)
                .propagate_natural_height(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .css_classes(["card"])
                .build();
            dialog.set_extra_child(Some(&scroll));
        }
        dialog.add_response("skip", tr("Skip This Version"));
        dialog.add_response("later", tr("Later"));
        if installed {
            dialog.add_response("update", tr("Update Now"));
            dialog.set_response_appearance("update", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("update"));
        } else {
            dialog.add_response("open", tr("Open GitHub"));
            dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
        }
        dialog.set_close_response("later");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            let Some(app) = weak.upgrade() else { return };
            match response {
                "skip" => {
                    app.config.borrow_mut().skipped_version = Some(release.tag.clone());
                    app.config.borrow().save();
                }
                "open" => gtk::UriLauncher::new(&release.url).launch(Some(&app.window), None::<&gio::Cancellable>, |_| {}),
                "update" => app.install_update(&release),
                _ => {}
            }
        });
        dialog.present(Some(&self.window));
    }

    fn install_update(self: &Rc<Self>, release: &Release) {
        let dialog = adw::AlertDialog::new(
            Some(&trf("Updating to Link Studio {}", &[&release.version])),
            Some(tr("Downloading and installing the new version. If it has to be built on this computer, this takes a few minutes.")),
        );
        let spinner = gtk::Spinner::builder().spinning(true).build();
        let status = gtk::Label::builder()
            .label(tr("Starting…"))
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["dim-label"])
            .build();
        let status_row = gtk::Box::builder().spacing(10).build();
        status_row.append(&spinner);
        status_row.append(&status);
        let log = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        let details = gtk::Expander::builder()
            .label(tr("Details"))
            .child(
                &gtk::ScrolledWindow::builder()
                    .min_content_height(160)
                    .hscrollbar_policy(gtk::PolicyType::Never)
                    .child(&log)
                    .build(),
            )
            .build();
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).build();
        content.append(&status_row);
        content.append(&details);
        dialog.set_extra_child(Some(&content));
        dialog.add_response("close", tr("Close"));
        dialog.set_response_enabled("close", false);
        dialog.set_can_close(false);
        dialog.present(Some(&self.window));

        debug!("update: installing {}", release.tag);
        let argv = ["sh", "-c", INSTALL_SCRIPT, "linkstudio-update", &release.tag, &release.version];
        let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_ref()).collect();
        let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_MERGE;
        let process = match gio::Subprocess::newv(&argv, flags) {
            Ok(process) => process,
            Err(err) => {
                dialog.set_can_close(true);
                dialog.force_close();
                self.remember_notified(&release.tag, None);
                return self.update_message(tr("The update failed"), &trf("Error: {}", &[&err]));
            }
        };
        let reader = gio::DataInputStream::new(&process.stdout_pipe().expect("stdout is piped"));
        let buffer = log.buffer();
        let weak = Rc::downgrade(self);
        let (tag, version) = (release.tag.clone(), release.version.clone());
        glib::spawn_future_local(async move {
            while let Ok(Some(line)) = reader.read_line_utf8_future(glib::Priority::DEFAULT).await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                debug!("update: {line}");
                status.set_label(line);
                buffer.insert(&mut buffer.end_iter(), &format!("{line}\n"));
                log.scroll_to_iter(&mut buffer.end_iter(), 0.0, false, 0.0, 1.0);
            }
            let ok = process.wait_future().await.is_ok() && process.is_successful();
            debug!("update: install finished, success = {ok}");
            spinner.set_spinning(false);
            spinner.set_visible(false);
            dialog.set_response_enabled("close", true);
            dialog.set_can_close(true);
            if ok {
                dialog.force_close();
                if let Some(app) = weak.upgrade() {
                    app.offer_restart(&version);
                }
            } else {
                // Not a "Later": offer it again at the next check.
                if let Some(app) = weak.upgrade() {
                    app.remember_notified(&tag, None);
                }
                dialog.set_heading(Some(tr("The update failed")));
                dialog.set_body(tr("Link Studio was not changed. See the details below."));
                details.set_expanded(true);
            }
        });
    }

    fn offer_restart(self: &Rc<Self>, version: &str) {
        let dialog = adw::AlertDialog::new(
            Some(&trf("Link Studio {} is installed", &[&version])),
            Some(tr("Restart Link Studio to use the new version.")),
        );
        dialog.add_responses(&[("later", tr("Later")), ("restart", tr("Restart Now"))]);
        dialog.set_response_appearance("restart", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("restart"));
        dialog.set_close_response("later");
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            let Some(app) = weak.upgrade() else { return };
            if response != "restart" {
                return;
            }
            // Only one Link Studio can run, so the new one starts once this has quit.
            let exe = glib::home_dir().join(".local/bin/linkstudio");
            let started = std::process::Command::new("sh")
                .arg("-c")
                .arg("sleep 1; exec \"$0\"")
                .arg(&exe)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            if started.is_ok() {
                if let Some(application) = app.window.application() {
                    application.quit();
                }
            }
        });
        dialog.present(Some(&self.window));
    }

    /// The "Updates" group in Preferences → General.
    pub(super) fn update_preferences_group(self: &Rc<Self>) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder().title(tr("Updates")).build();
        let auto = adw::SwitchRow::builder()
            .title(tr("Check for updates automatically"))
            .subtitle(tr("From GitHub, as often as you choose below"))
            .active(self.config.borrow().auto_update_check)
            .build();
        let days = self.config.borrow().update_check_days;
        let labels: Vec<&str> = INTERVALS.iter().map(|(_, label)| tr(label)).collect();
        // A value set by hand in the file is shown as the nearest choice.
        let selected = INTERVALS
            .iter()
            .enumerate()
            .min_by_key(|(_, (d, _))| d.abs_diff(days))
            .map_or(2, |(i, _)| i);
        let often = adw::ComboRow::builder()
            .title(tr("How often"))
            .model(&gtk::StringList::new(&labels))
            .selected(selected as u32)
            .sensitive(self.config.borrow().auto_update_check)
            .build();
        let on_start = adw::SwitchRow::builder()
            .title(tr("Check when Link Studio starts"))
            .subtitle(tr("Also looks for a new version each time Link Studio starts, at most once an hour"))
            .active(self.config.borrow().update_check_on_start)
            .build();
        let last = self.config.borrow().last_update_check;
        let when = (last > 0)
            .then(|| glib::DateTime::from_unix_local(last).ok().and_then(|d| d.format("%x").ok()))
            .flatten()
            .map(|d| d.to_string())
            .unwrap_or_else(|| tr("never").to_owned());
        let now = adw::ActionRow::builder()
            .title(tr("Check for updates now"))
            .subtitle(trf("Version {} · last checked: {}", &[&env!("CARGO_PKG_VERSION"), &when]))
            .build();
        let check = gtk::Button::builder().label(tr("Check")).valign(gtk::Align::Center).build();
        now.add_suffix(&check);
        group.add(&auto);
        group.add(&often);
        group.add(&on_start);
        group.add(&now);

        let weak = Rc::downgrade(self);
        let often_row = often.clone();
        auto.connect_active_notify(move |row| {
            let Some(app) = weak.upgrade() else { return };
            often_row.set_sensitive(row.is_active());
            app.config.borrow_mut().auto_update_check = row.is_active();
            app.config.borrow().save();
        });
        let weak = Rc::downgrade(self);
        often.connect_selected_notify(move |row| {
            let Some(app) = weak.upgrade() else { return };
            let Some((days, _)) = INTERVALS.get(row.selected() as usize) else { return };
            debug!("update: check every {days} days");
            app.config.borrow_mut().update_check_days = *days;
            app.config.borrow().save();
        });
        let weak = Rc::downgrade(self);
        on_start.connect_active_notify(move |row| {
            let Some(app) = weak.upgrade() else { return };
            app.config.borrow_mut().update_check_on_start = row.is_active();
            app.config.borrow().save();
        });
        check.connect_clicked(|_| check_for_updates(true));
        group
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.2"), Some((0, 2, 0)));
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert_eq!(parse_version("v1.2.3; rm -rf /"), None);
        assert_eq!(parse_version("latest"), None);
        assert!(is_newer("v99.0.0"));
        assert!(!is_newer(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!is_newer("v0.0.1"));
    }

    #[test]
    fn when_checks_are_due() {
        let day = 24 * 3600;
        let now = 1_000 * day;
        assert!(auto_due(true, 1, now - day, now));
        assert!(!auto_due(true, 7, now - 6 * day, now));
        assert!(auto_due(true, 7, now - 7 * day, now));
        assert!(!auto_due(false, 1, 0, now));
        assert!(auto_due(true, 30, 0, now));
        // Hand-edited values stay between a day and a year.
        assert_eq!(interval_secs(0), day);
        assert_eq!(interval_secs(10_000), 365 * day);
        assert!(start_due(true, now - 2 * 3600, now));
        assert!(!start_due(true, now - 600, now));
        assert!(!start_due(false, 0, now));
    }

    #[test]
    fn reminders() {
        let day = 24 * 3600;
        let now = 1_000 * day;
        let told = |tag: &str, at: Option<i64>| Notified { tag: tag.into(), at };
        // A new release, or never told: tell.
        assert!(should_remind("v1.1.0", Some(&told("v1.0.0", Some(now))), now, Some(30)));
        assert!(should_remind("v1.0.0", None, now, Some(1)));
        // The same release within the interval: not again; after it: again.
        assert!(!should_remind("v1.0.0", Some(&told("v1.0.0", Some(now - 6 * day))), now, Some(7)));
        assert!(should_remind("v1.0.0", Some(&told("v1.0.0", Some(now - 7 * day))), now, Some(7)));
        assert!(!should_remind("v1.0.0", Some(&told("v1.0.0", Some(now - 3600))), now, Some(1)));
        // Automatic check off: seven days.
        assert!(!should_remind("v1.0.0", Some(&told("v1.0.0", Some(now - 6 * day))), now, None));
        assert!(should_remind("v1.0.0", Some(&told("v1.0.0", Some(now - 7 * day))), now, None));
        // No timestamp, or one in the future: tell.
        assert!(should_remind("v1.0.0", Some(&told("v1.0.0", None)), now, Some(30)));
        assert!(should_remind("v1.0.0", Some(&told("v1.0.0", Some(now + day))), now, Some(30)));
    }

    #[test]
    fn retries_after_failures() {
        let mut retries = Retries::default();
        let delays: Vec<Option<u64>> = (0..5).map(|_| retries.after_failure()).collect();
        assert_eq!(delays, [Some(120), Some(600), Some(1800), None, None]);
        // A success, or a new scheduled check, gives all three back.
        retries.reset();
        assert_eq!(retries.after_failure(), Some(120));
    }

    /// A release newer than any real one, last mentioned at `at`.
    fn put_off(at: Option<i64>, last_check: i64) -> Config {
        Config {
            auto_update_check: true,
            update_check_days: 30,
            last_update_check: last_check,
            update_notified: Some(Notified { tag: "v99.0.0".into(), at }),
            ..Config::default()
        }
    }

    #[test]
    fn reminders_are_not_pushed_back() {
        let day = 24 * 3600;
        let told = 1_000 * day;
        // A start-up check on day 29 does not move the reminder on day 30.
        let mut config = put_off(Some(told), told + 29 * day);
        assert!(!interval_check_due(&config, told + 29 * day + 3600));
        assert!(interval_check_due(&config, told + 30 * day));
        // Skipped, or automatic checks off: no reminder.
        config.skipped_version = Some("v99.0.0".into());
        assert!(!interval_check_due(&config, told + 30 * day));
        config.skipped_version = None;
        config.auto_update_check = false;
        assert!(!interval_check_due(&config, told + 30 * day));
        // Already updated to it: nothing to remind about.
        let mut config = put_off(Some(told), told + 29 * day);
        config.update_notified = Some(Notified { tag: format!("v{}", env!("CARGO_PKG_VERSION")), at: Some(told) });
        assert!(!interval_check_due(&config, told + 30 * day));
        // A failed installation (no time) is offered again at once.
        assert!(interval_check_due(&put_off(None, told), told + 3600));
    }

    #[test]
    fn retries_stop_when_not_wanted() {
        let now = 1_000 * 24 * 3600;
        let mut config = Config { auto_update_check: false, update_check_on_start: true, last_update_check: 0, ..Config::default() };
        assert!(retry_wanted(&config, true, now));
        // The start-up check has already succeeded, or a manual one did meanwhile.
        assert!(!retry_wanted(&config, false, now));
        config.last_update_check = now - 60;
        assert!(!retry_wanted(&config, true, now));
        // Turned off while waiting.
        config.last_update_check = 0;
        config.update_check_on_start = false;
        assert!(!retry_wanted(&config, true, now));
        config.auto_update_check = true;
        assert!(retry_wanted(&config, false, now));
    }

    #[test]
    fn releases() {
        let release = release_info(r#"{"tag_name":"v1.2.3","body":"- New","html_url":"https://example.org/r"}"#).unwrap();
        assert_eq!((release.tag.as_str(), release.version.as_str(), release.notes.as_str()), ("v1.2.3", "1.2.3", "• New"));
        assert!(release_info(r#"{"tag_name":"v1.2.3","prerelease":true}"#).is_err());
        assert!(release_info(r#"{"tag_name":"v1.2.3","draft":true}"#).is_err());
        assert!(release_info(r#"{"tag_name":"nightly"}"#).is_err());
        assert!(release_info("not json").is_err());
    }

    #[test]
    fn long_notes_are_cut_at_a_line() {
        let text = plain_notes(&"A line of release notes.\n".repeat(100));
        assert!(text.ends_with("\n…") && text.chars().count() < 920);
    }

    #[test]
    fn notes() {
        let text = plain_notes("## What's new\n- **Updates** from `GitHub`\n```\ncode\n```");
        assert_eq!(text, "What's new\n• Updates from GitHub\ncode");
    }
}
