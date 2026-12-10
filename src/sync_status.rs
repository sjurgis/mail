//! The Sync status page and the sync line under each account in the
//! sidebar. Once a second while the page shows (every five seconds
//! otherwise, for the sidebar) the core reports what each account has
//! stored (`Core::sync_status`); speed is the change in those counts over
//! the last 30 seconds.

use crate::{AppWindow, InboxState, SyncAccountView, SyncFolderView, SyncStatusUi};
use flectar_mail_core::sync_status::AccountSyncStatus;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(30);

/// One account's totals at a moment, for its speed.
#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    headers: i64,
    bodies: i64,
    bytes: i64,
}

pub(crate) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &tokio::runtime::Handle,
) {
    let (sender, receiver) = std::sync::mpsc::channel::<Vec<AccountSyncStatus>>();
    let busy = Arc::new(AtomicBool::new(false));
    let samples = Rc::new(RefCell::new(HashMap::<i64, VecDeque<Sample>>::new()));
    let timer = Box::leak(Box::new(slint::Timer::default()));
    let app = app.as_weak();
    let state = Rc::downgrade(state);
    let runtime = runtime.clone();
    let mut tick = 0u64;
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            let (Some(app), Some(state)) = (app.upgrade(), state.upgrade()) else {
                return;
            };
            tick += 1;
            if let Some(accounts) = receiver.try_iter().last() {
                show(&app, &state, &samples, accounts);
            }
            let shown = app.get_active_view() == "settings" && app.get_settings_tab() == "Status";
            if !shown && tick % 5 != 0 {
                return;
            }
            let Some(core) = state.borrow().core.as_ref().map(|core| core.file_core()) else {
                return;
            };
            if busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let sender = sender.clone();
            let busy = busy.clone();
            runtime.spawn(async move {
                if let Ok(accounts) = core.sync_status().await {
                    let _ = sender.send(accounts);
                }
                busy.store(false, Ordering::SeqCst);
            });
        },
    );
}

/// What an account holds and has left, as the page and sidebar count it.
struct Totals {
    /// Messages the server holds in the folders that sync. Gmail's All Mail
    /// repeats its labels, so there it counts All Mail, Spam and Trash.
    server: Option<i64>,
    headers: i64,
    bodies: i64,
    bytes: i64,
    /// Bodies count towards progress when the account downloads them all.
    with_bodies: bool,
}

impl Totals {
    fn of(account: &AccountSyncStatus) -> Self {
        let synced = || account.folders.iter().filter(|folder| folder.synced);
        let all_mail = synced().find(|folder| folder.role.as_deref() == Some("all"));
        let counted = |folder: &&flectar_mail_core::sync_status::FolderSyncStatus| match all_mail {
            Some(_) => matches!(folder.role.as_deref(), Some("all" | "spam" | "trash")),
            None => true,
        };
        let known = synced().filter(counted).all(|folder| folder.server.is_some());
        Self {
            server: known.then(|| synced().filter(counted).filter_map(|f| f.server).sum()),
            headers: account.folders.iter().map(|folder| folder.headers).sum(),
            bodies: account.folders.iter().map(|folder| folder.bodies).sum(),
            bytes: account.folders.iter().map(|folder| folder.body_bytes).sum(),
            with_bodies: account.download == "everything",
        }
    }

    /// Messages still to download: headers, and bodies when they count.
    fn remaining(&self) -> Option<i64> {
        let headers = self.server.map(|server| (server - self.headers).max(0));
        let bodies = if self.with_bodies {
            (self.headers - self.bodies).max(0)
        } else {
            0
        };
        headers.map(|headers| headers + bodies)
    }

    fn progress(&self) -> f32 {
        let Some(server) = self.server.filter(|server| *server > 0) else {
            return if self.server == Some(0) { 1.0 } else { -1.0 };
        };
        let done = self.headers.min(server) + if self.with_bodies { self.bodies.min(server) } else { 0 };
        let target = server * if self.with_bodies { 2 } else { 1 };
        (done as f32 / target as f32).clamp(0.0, 1.0)
    }
}

fn show(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    samples: &Rc<RefCell<HashMap<i64, VecDeque<Sample>>>>,
    accounts: Vec<AccountSyncStatus>,
) {
    let now = Instant::now();
    let mut lines = HashMap::new();
    let mut views = Vec::new();
    for account in &accounts {
        let totals = Totals::of(account);
        let progress = totals.progress();
        let remaining = totals.remaining();
        // Speed over the last 30 seconds of samples.
        let mut samples = samples.borrow_mut();
        let history = samples.entry(account.id).or_default();
        history.push_back(Sample {
            at: now,
            headers: totals.headers,
            bodies: totals.bodies,
            bytes: totals.bytes,
        });
        while history
            .front()
            .is_some_and(|sample| now.duration_since(sample.at) > WINDOW)
        {
            history.pop_front();
        }
        let first = *history.front().expect("just pushed");
        let seconds = now.duration_since(first.at).as_secs_f64();
        let (messages_per_second, bytes_per_second) = if seconds >= 2.0 {
            (
                ((totals.headers - first.headers).max(0) + (totals.bodies - first.bodies).max(0))
                    as f64
                    / seconds,
                (totals.bytes - first.bytes).max(0) as f64 / seconds,
            )
        } else {
            (0.0, 0.0)
        };
        let line = if progress < 0.0 {
            "Syncing".to_owned()
        } else if progress < 0.999 {
            format!("Syncing {}%", (progress * 100.0).floor() as i64)
        } else {
            "Up to date".to_owned()
        };
        if let Ok(id) = i32::try_from(account.id) {
            lines.insert(id, line);
        }
        let eta = match (remaining, messages_per_second > 0.01) {
            (Some(0), _) => "Nothing left".to_owned(),
            (Some(left), true) => format!("about {} left", duration(left as f64 / messages_per_second)),
            (Some(_), false) => "ETA unknown (not moving)".to_owned(),
            (None, _) => "ETA unknown (server count not reported yet)".to_owned(),
        };
        let folders = account
            .folders
            .iter()
            .map(|folder| folder_view(account, folder, &totals))
            .collect::<Vec<_>>();
        views.push(SyncAccountView {
            id: account.id as i32,
            email: account.email.as_str().into(),
            connection: connection(account).into(),
            reason: account.error.clone().unwrap_or_default().into(),
            activity: activity(account).into(),
            last_check: account
                .caught_up_at
                .map_or("Never up to date yet".to_owned(), |at| {
                    format!("Last up to date {}", clock(at))
                })
                .into(),
            history: format!(
                "Mail history: {} · Download: {}",
                or_default(&account.mail_history),
                or_default(&account.download)
            )
            .into(),
            summary: format!(
                "{} of {} messages stored · {} bodies{} · {}",
                count(totals.headers),
                totals.server.map_or("?".to_owned(), count),
                count(totals.bodies),
                if totals.with_bodies { "" } else { " (bodies download on open)" },
                remaining.map_or("remaining unknown".to_owned(), |left| format!("{} to go", count(left))),
            )
            .into(),
            progress,
            rate: format!(
                "{messages_per_second:.1} msgs/s · {:.2} MB/s",
                bytes_per_second / 1_000_000.0
            )
            .into(),
            eta: eta.into(),
            storage: format!("{} stored", size(account.stored_bytes)).into(),
            folders: ModelRc::new(VecModel::from(folders)),
            errors: ModelRc::new(VecModel::from(
                account
                    .failures
                    .iter()
                    .map(|failure| {
                        format!(
                            "{} · {}{}: {} (tried {}×{})",
                            clock(failure.updated_at),
                            failure.stage,
                            failure.folder.as_deref().map(|f| format!(" in {f}")).unwrap_or_default(),
                            failure.error,
                            failure.attempts,
                            failure
                                .next_retry_at
                                .map(|at| format!(", next {}", clock(at)))
                                .unwrap_or_default()
                        )
                        .into()
                    })
                    .collect::<Vec<slint::SharedString>>(),
            )),
        });
    }
    let ui = app.global::<SyncStatusUi>();
    ui.set_accounts(ModelRc::new(VecModel::from(views)));
    ui.set_updated(format!("Updated {}.", chrono::Local::now().format("%H:%M:%S")).into());
    let changed = {
        let mut inbox = state.borrow_mut();
        let changed = inbox.sync_lines != lines;
        inbox.sync_lines = lines;
        changed
    };
    if changed {
        crate::sidebar_model::refresh_sidebar(state);
    }
}

fn folder_view(
    account: &AccountSyncStatus,
    folder: &flectar_mail_core::sync_status::FolderSyncStatus,
    totals: &Totals,
) -> SyncFolderView {
    // Gmail's All Mail stores here only what no label folder did; the rest
    // of its messages are counted in their folders.
    let all_mail = folder.role.as_deref() == Some("all");
    let stored = if all_mail {
        totals.headers
            - account
                .folders
                .iter()
                .filter(|f| matches!(f.role.as_deref(), Some("spam" | "trash")))
                .map(|f| f.headers)
                .sum::<i64>()
    } else {
        folder.headers
    };
    let left = folder.server.map(|server| (server - stored).max(0));
    let state = if !folder.synced {
        "Not synced"
    } else if folder.uidvalidity.is_none() {
        "Never opened"
    } else if folder.backfill_cursor.is_none() {
        "History not started"
    } else if !folder.backfill_done {
        "Backfilling"
    } else if left.is_some_and(|left| left > 0) {
        "History done"
    } else {
        "Up to date"
    };
    SyncFolderView {
        name: folder.path.as_str().into(),
        state: state.into(),
        server: folder.server.map_or("?".to_owned(), count).into(),
        headers: if all_mail {
            format!("{} (+{} in folders)", count(folder.headers), count((stored - folder.headers).max(0)))
        } else {
            count(folder.headers)
        }
        .into(),
        bodies: count(folder.bodies).into(),
        remaining: left.map_or("?".to_owned(), count).into(),
        progress: match folder.server {
            Some(0) => 1.0,
            Some(server) => (stored as f32 / server as f32).clamp(0.0, 1.0),
            None => -1.0,
        },
        uidvalidity: folder.uidvalidity.map_or("—".to_owned(), |v| v.to_string()).into(),
        uid: format!(
            "{}{}{}",
            folder.last_uid,
            folder.uidnext.map(|next| format!(" / next {next}")).unwrap_or_default(),
            folder
                .backfill_cursor
                .filter(|_| !folder.backfill_done)
                .map(|cursor| format!(" · back to {cursor}"))
                .unwrap_or_default()
        )
        .into(),
        synced: folder.synced,
    }
}

fn connection(account: &AccountSyncStatus) -> String {
    let now = chrono::Utc::now().timestamp_millis();
    if let Some(at) = account.retry_at.filter(|at| *at > now) {
        return format!("Waiting · tries again at {}", clock(at));
    }
    match account.state.as_str() {
        "needs_reauth" => "Needs signing in again".to_owned(),
        "error" => "Error".to_owned(),
        _ if account.error.is_some() => "Error".to_owned(),
        _ if account.activity.iter().any(|(_, age)| *age < 120)
            || account.activity.iter().any(|(text, _)| text.contains("IDLE")) =>
        {
            "Connected".to_owned()
        }
        state => format!("Idle ({state})"),
    }
}

fn activity(account: &AccountSyncStatus) -> String {
    let lanes = account
        .activity
        .iter()
        .filter(|(_, age)| *age < 600)
        .map(|(text, age)| format!("{text} ({} ago)", duration(*age as f64)))
        .collect::<Vec<_>>();
    if lanes.is_empty() {
        "Nothing in progress".to_owned()
    } else {
        lanes.join(" · ")
    }
}

fn or_default(value: &str) -> &str {
    if value.is_empty() { "default" } else { value }
}

fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(String::new, |at| {
        let at = at.with_timezone(&chrono::Local);
        if at.date_naive() == chrono::Local::now().date_naive() {
            at.format("%H:%M:%S").to_string()
        } else {
            at.format("%-d %b %H:%M").to_string()
        }
    })
}

fn count(value: i64) -> String {
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    if value < 0 { format!("-{out}") } else { out }
}

fn size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    if bytes >= 1e9 {
        format!("{:.2} GB", bytes / 1e9)
    } else if bytes >= 1e6 {
        format!("{:.1} MB", bytes / 1e6)
    } else {
        format!("{:.0} KB", bytes / 1e3)
    }
}

fn duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else if seconds < 86_400 {
        format!("{}h {}m", seconds / 3600, seconds % 3600 / 60)
    } else {
        format!("{}d {}h", seconds / 86_400, seconds % 86_400 / 3600)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn numbers_read_easily() {
        assert_eq!(super::count(150_025), "150,025");
        assert_eq!(super::count(42), "42");
        assert_eq!(super::duration(3725.0), "1h 2m");
        assert_eq!(super::size(2_500_000), "2.5 MB");
    }
}
