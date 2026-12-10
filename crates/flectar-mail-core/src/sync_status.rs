//! What mail sync has done and is doing, for the Sync status screen: per
//! account its connection, what it is busy with, and per folder what the
//! server holds next to what is stored here. Counts come from the database;
//! the activity is noted by the sync engine as it goes, in memory only.

use crate::Core;
use crate::error::Result;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// What each of an account's sync lanes (new mail, history, bodies) is
/// doing, and since when.
type Lanes = HashMap<(i64, &'static str), (String, Instant)>;
static ACTIVITY: Mutex<Option<Lanes>> = Mutex::new(None);

/// One of the account's sync lanes is now doing this ("Backfilling INBOX").
pub(crate) fn note(account_id: i64, lane: &'static str, activity: impl Into<String>) {
    if let Ok(mut map) = ACTIVITY.lock() {
        map.get_or_insert_with(HashMap::new)
            .insert((account_id, lane), (activity.into(), Instant::now()));
    }
}

/// What the account's lanes are doing, each with how many seconds ago it
/// started, newest first.
fn activity(account_id: i64) -> Vec<(String, u64)> {
    let mut lanes = ACTIVITY
        .lock()
        .ok()
        .and_then(|map| {
            Some(
                map.as_ref()?
                    .iter()
                    .filter(|((account, _), _)| *account == account_id)
                    .map(|(_, (text, since))| (text.clone(), since.elapsed().as_secs()))
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap_or_default();
    lanes.sort_by_key(|(_, age)| *age);
    lanes
}

#[derive(Debug, Clone, Default)]
pub struct FolderSyncStatus {
    pub id: i64,
    pub path: String,
    pub role: Option<String>,
    /// Left out of sync on this device, or never synced (Gmail's views).
    pub synced: bool,
    /// The server's message count, from its last STATUS (or SELECT) report.
    pub server: Option<i64>,
    /// Messages whose headers are stored here.
    pub headers: i64,
    /// Of those, messages whose body is stored here, and their sizes.
    pub bodies: i64,
    pub body_bytes: i64,
    pub uidvalidity: Option<i64>,
    pub uidnext: Option<i64>,
    /// The highest UID synced forward.
    pub last_uid: i64,
    /// How far back history has been fetched: the lowest UID asked for.
    pub backfill_cursor: Option<i64>,
    pub backfill_done: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SyncFailure {
    pub stage: String,
    pub folder: Option<String>,
    pub error: String,
    pub attempts: i64,
    pub updated_at: i64,
    pub next_retry_at: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct AccountSyncStatus {
    pub id: i64,
    pub email: String,
    /// The accounts table's sync state: "idle", "syncing", "error",
    /// "needs_reauth"…
    pub state: String,
    pub error: Option<String>,
    /// When a check last brought the account up to date.
    pub caught_up_at: Option<i64>,
    /// When an account waiting out a failure tries again.
    pub retry_at: Option<i64>,
    /// What each sync lane did last, and how many seconds ago it began.
    pub activity: Vec<(String, u64)>,
    pub mail_history: String,
    pub download: String,
    pub folders: Vec<FolderSyncStatus>,
    pub failures: Vec<SyncFailure>,
    /// Bytes of message bodies and of downloaded attachments stored here.
    pub stored_bytes: i64,
}

impl Core {
    /// Every mail account's sync, as the database and the engine see it now.
    pub async fn sync_status(&self) -> Result<Vec<AccountSyncStatus>> {
        let mut accounts = self
            .db
            .read(|conn| {
                let mut accounts = conn
                    .prepare(
                        "SELECT id, COALESCE(email, ''), sync_state, sync_error, caught_up_at,
                                sync_retry_at,
                                COALESCE(json_extract(settings_json, '$.mailHistory'), ''),
                                COALESCE(json_extract(settings_json, '$.download'), ''),
                                COALESCE(json_extract(settings_json, '$.unsyncedFolders'), '[]')
                           FROM accounts WHERE mail_protocol <> 'local'
                          ORDER BY sort_order, id",
                    )?
                    .query_map([], |r| {
                        Ok((
                            AccountSyncStatus {
                                id: r.get(0)?,
                                email: r.get(1)?,
                                state: r.get(2)?,
                                error: r.get(3)?,
                                caught_up_at: r.get(4)?,
                                retry_at: r.get(5)?,
                                mail_history: r.get(6)?,
                                download: r.get(7)?,
                                ..Default::default()
                            },
                            r.get::<_, String>(8)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut counts = HashMap::<i64, (i64, i64, i64)>::new();
                let mut stmt = conn.prepare(
                    "SELECT folder_id, COUNT(*),
                            SUM(body_state = 'cached'),
                            SUM(CASE WHEN body_state = 'cached' THEN COALESCE(size, 0) ELSE 0 END)
                       FROM messages WHERE folder_id IS NOT NULL GROUP BY folder_id",
                )?;
                for row in stmt.query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
                })? {
                    let (folder, count) = row?;
                    counts.insert(folder, count);
                }
                let mut attachments = HashMap::<i64, i64>::new();
                let mut stmt = conn.prepare(
                    "SELECT m.account_id, SUM(COALESCE(a.size, 0) * 3 / 4)
                       FROM attachments a JOIN messages m ON m.id = a.message_id
                      WHERE a.file_path IS NOT NULL GROUP BY m.account_id",
                )?;
                for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))? {
                    let (account, bytes) = row?;
                    attachments.insert(account, bytes);
                }
                for (account, unsynced) in &mut accounts {
                    let unsynced: Vec<String> = serde_json::from_str(unsynced).unwrap_or_default();
                    let mut stmt = conn.prepare(
                        "SELECT id, path, role, selectable, server_messages, uidvalidity, uidnext,
                                last_seen_uid, backfill_cursor, backfill_done
                           FROM folders WHERE account_id = ?1 ORDER BY
                           CASE role WHEN 'inbox' THEN 0 WHEN 'sent' THEN 1 WHEN 'drafts' THEN 2
                                     WHEN 'archive' THEN 3 WHEN 'all' THEN 5 ELSE 4 END, path",
                    )?;
                    account.folders = stmt
                        .query_map([account.id], |r| {
                            let path: String = r.get(1)?;
                            let role: Option<String> = r.get(2)?;
                            let selectable = r.get::<_, i64>(3)? != 0;
                            Ok(FolderSyncStatus {
                                id: r.get(0)?,
                                synced: selectable
                                    && !crate::sync::folder_map::skips_all_mail(
                                        &path,
                                        role.as_deref(),
                                    ),
                                path,
                                role,
                                server: r.get(4)?,
                                uidvalidity: r.get(5)?,
                                uidnext: r.get(6)?,
                                last_uid: r.get(7)?,
                                backfill_cursor: r.get(8)?,
                                backfill_done: r.get::<_, i64>(9)? != 0,
                                ..Default::default()
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    for folder in &mut account.folders {
                        if unsynced.contains(&folder.path) {
                            folder.synced = false;
                        }
                        if let Some(&(headers, bodies, bytes)) = counts.get(&folder.id) {
                            folder.headers = headers;
                            folder.bodies = bodies;
                            folder.body_bytes = bytes;
                        }
                    }
                    account.stored_bytes = account
                        .folders
                        .iter()
                        .map(|folder| folder.body_bytes)
                        .sum::<i64>()
                        + attachments.get(&account.id).copied().unwrap_or(0);
                    account.failures = conn
                        .prepare(
                            "SELECT s.stage, f.path, s.last_error, s.attempts, s.updated_at,
                                    s.next_retry_at
                               FROM sync_failures s LEFT JOIN folders f ON f.id = s.folder_id
                              WHERE s.account_id = ?1 ORDER BY s.updated_at DESC LIMIT 8",
                        )?
                        .query_map([account.id], |r| {
                            Ok(SyncFailure {
                                stage: r.get(0)?,
                                folder: r.get(1)?,
                                error: r.get(2)?,
                                attempts: r.get(3)?,
                                updated_at: r.get(4)?,
                                next_retry_at: r.get(5)?,
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                }
                Ok(accounts
                    .into_iter()
                    .map(|(account, _)| account)
                    .collect::<Vec<_>>())
            })
            .await?;
        for account in &mut accounts {
            account.activity = activity(account.id);
        }
        Ok(accounts)
    }
}
