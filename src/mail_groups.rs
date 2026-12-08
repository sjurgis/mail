//! Date sections for the virtualized mailbox list.

use crate::{EmailRow, MailListEntry, mail::MailMessage, mail_view_model::same_email_row};
use chrono::{DateTime, Datelike, Duration, Local, Utc};
use flectar_mail_core::models::ListOrder;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct MailGroupState {
    pub collapsed: HashSet<String>,
    pub opening: HashSet<String>,
    pub closing: HashSet<String>,
    generations: HashMap<String, u64>,
    next_generation: u64,
}

/// Earlier years and their months start folded, so the list reads as a short
/// run of years that open into months, and the next year is always one
/// scroll away. Their entries in `collapsed` record that they were opened.
fn starts_collapsed(key: &str) -> bool {
    key.starts_with("year:") || key.starts_with("ym:")
}

fn state_key(key: &str) -> String {
    if starts_collapsed(key) {
        format!("open:{key}")
    } else {
        key.to_owned()
    }
}

impl MailGroupState {
    pub fn is_collapsed(&self, key: &str) -> bool {
        self.collapsed.contains(&state_key(key)) != starts_collapsed(key)
    }

    /// Flips the stored state and returns whether the group is now expanded.
    fn flip(&mut self, key: &str) -> bool {
        let expanded = self.is_collapsed(key);
        let stored = state_key(key);
        if !self.collapsed.remove(&stored) {
            self.collapsed.insert(stored);
        }
        expanded
    }

    pub fn clear(&mut self) {
        self.collapsed.clear();
        self.opening.clear();
        self.closing.clear();
        self.generations.clear();
        self.next_generation = self.next_generation.wrapping_add(1);
    }

    /// Returns the generation and whether the group is now expanded.
    pub fn toggle(&mut self, key: &str) -> (u64, bool) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.generations.insert(key.to_owned(), generation);
        let expanded = self.flip(key);
        if expanded {
            self.closing.remove(key);
            self.opening.insert(key.to_owned());
        } else {
            self.opening.remove(key);
            self.closing.insert(key.to_owned());
        }
        (generation, expanded)
    }

    pub fn reveal(&mut self, key: &str) {
        if self.is_collapsed(key) {
            self.flip(key);
            self.next_generation = self.next_generation.wrapping_add(1);
            self.generations.insert(key.to_owned(), self.next_generation);
            self.closing.remove(key);
            self.opening.remove(key);
        }
    }

    pub fn finish_transition(&mut self, key: &str, generation: u64) -> bool {
        if self.generations.get(key).copied() != Some(generation) {
            return false;
        }
        self.opening.remove(key) | self.closing.remove(key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DateGroup {
    key: String,
    /// What the section's header says: a named recent period, a month of
    /// this year ("month-1" to "month-12"), or an earlier year's number.
    kind: String,
    /// The year section holding an earlier year's month, as key and kind.
    parent: Option<(String, String)>,
}

const MONTH_KINDS: [&str; 12] = [
    "month-1", "month-2", "month-3", "month-4", "month-5", "month-6", "month-7", "month-8",
    "month-9", "month-10", "month-11", "month-12",
];

fn date_group(timestamp_ms: i64, now: DateTime<Local>) -> DateGroup {
    let Some(date) = DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
        .map(|date| date.with_timezone(&Local))
        .filter(|_| timestamp_ms > 0)
    else {
        return DateGroup {
            key: "unknown".into(),
            kind: "unknown".into(),
            parent: None,
        };
    };
    let day = date.date_naive();
    let today = now.date_naive();
    let yesterday = today - Duration::days(1);
    let this_week = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
    let last_week = this_week - Duration::days(7);
    let (previous_year, previous_month) = if now.month() == 1 {
        (now.year() - 1, 12)
    } else {
        (now.year(), now.month() - 1)
    };

    let (key, kind) = if day >= today {
        (format!("day:{today}"), "today")
    } else if day == yesterday {
        (format!("day:{yesterday}"), "yesterday")
    } else if day >= this_week {
        (format!("week:{this_week}"), "this-week")
    } else if day >= last_week {
        (format!("week:{last_week}"), "last-week")
    } else if date.year() == now.year() && date.month() == now.month() {
        (format!("month:{}-{:02}", date.year(), date.month()), "this-month")
    } else if date.year() == previous_year && date.month() == previous_month {
        (format!("month:{}-{:02}", date.year(), date.month()), "last-month")
    } else if date.year() == now.year() {
        (
            format!("month:{}-{:02}", date.year(), date.month()),
            MONTH_KINDS[date.month0() as usize],
        )
    } else {
        // Earlier years get a section each, named by the year's number,
        // which opens into its months.
        return DateGroup {
            key: format!("ym:{}-{:02}", date.year(), date.month()),
            kind: MONTH_KINDS[date.month0() as usize].into(),
            parent: Some((format!("year:{}", date.year()), date.year().to_string())),
        };
    };
    DateGroup {
        key,
        kind: kind.into(),
        parent: None,
    }
}

#[cfg(test)]
pub(super) fn mail_group_key(timestamp_ms: i64, now: DateTime<Local>) -> String {
    date_group(timestamp_ms, now).key
}

/// The sections holding a message, outermost first.
pub(super) fn mail_group_keys(timestamp_ms: i64, now: DateTime<Local>) -> Vec<String> {
    let group = date_group(timestamp_ms, now);
    group
        .parent
        .map(|(key, _)| key)
        .into_iter()
        .chain(std::iter::once(group.key))
        .collect()
}

/// The list's rows with the date sections of `order` around them. The
/// sections run from the list's start, so oldest first they begin with the
/// older mail and end with today's.
pub(super) fn project_mail_list<M: std::borrow::Borrow<MailMessage>>(
    messages: &[M],
    rows: &[EmailRow],
    groups: &MailGroupState,
    group_by_date: bool,
    order: ListOrder,
    now: DateTime<Local>,
) -> Vec<MailListEntry> {
    debug_assert_eq!(messages.len(), rows.len());
    if !group_by_date {
        return rows
            .iter()
            .enumerate()
            .map(|(index, email)| message_entry(email, index, "", true, false))
            .collect();
    }

    // Keep source order within each section. A late sync can briefly deliver
    // rows out of date order, so gather by key and sort the sections by the
    // message nearest the list's start before flattening.
    let mut ordered = Vec::<(DateGroup, i64, Vec<&EmailRow>)>::new();
    let mut group_indices = HashMap::<String, usize>::new();
    let mut older_rows = Vec::new();
    for (message, row) in messages.iter().zip(rows) {
        let message = std::borrow::Borrow::borrow(message);
        let group = date_group(message.date_ms, now);
        // Every dated section is an accordion: the recent periods, then
        // this year's months, then a section per earlier year. Undated mail
        // stays visible as one flat run, regardless of collapse state.
        if group.kind == "unknown" {
            older_rows.push(row);
            continue;
        }
        if let Some(&index) = group_indices.get(&group.key) {
            let (_, first, group_rows) = &mut ordered[index];
            *first = match order {
                ListOrder::NewestFirst => (*first).max(message.date_ms),
                ListOrder::OldestFirst => (*first).min(message.date_ms),
            };
            group_rows.push(row);
        } else {
            group_indices.insert(group.key.clone(), ordered.len());
            ordered.push((group, message.date_ms, vec![row]));
        }
    }
    match order {
        ListOrder::NewestFirst => ordered.sort_by_key(|(_, first, _)| std::cmp::Reverse(*first)),
        ListOrder::OldestFirst => ordered.sort_by_key(|(_, first, _)| *first),
    }

    let mut entries = Vec::with_capacity(rows.len() + ordered.len());
    let mut display_index = 0;
    // The older mail is at the list's old end, its start when oldest first.
    if order == ListOrder::OldestFirst {
        push_flat(
            &mut entries,
            &mut display_index,
            std::mem::take(&mut older_rows),
        );
    }
    let mut parent_counts = HashMap::<&str, usize>::new();
    for (group, _, group_rows) in &ordered {
        if let Some((key, _)) = &group.parent {
            *parent_counts.entry(key.as_str()).or_default() += group_rows.len();
        }
    }
    let mut open_parent: Option<String> = None;
    for (group, _, group_rows) in &ordered {
        if let Some((parent_key, parent_kind)) = &group.parent {
            if open_parent.as_deref() != Some(parent_key) {
                open_parent = Some(parent_key.clone());
                let count = parent_counts.get(parent_key.as_str()).copied().unwrap_or(0);
                entries.push(header_entry(
                    parent_key,
                    parent_kind,
                    count,
                    !groups.is_collapsed(parent_key),
                ));
            }
            // A folded year hides its months along with their mail.
            if groups.is_collapsed(parent_key) {
                display_index += group_rows.len();
                continue;
            }
        } else {
            open_parent = None;
        }
        let collapsed = groups.is_collapsed(&group.key);
        entries.push(header_entry(&group.key, &group.kind, group_rows.len(), !collapsed));
        for row in group_rows {
            if !collapsed || groups.closing.contains(&group.key) {
                entries.push(message_entry(
                    row,
                    display_index,
                    &group.key,
                    !collapsed,
                    groups.opening.contains(&group.key),
                ));
            }
            display_index += 1;
        }
    }
    push_flat(&mut entries, &mut display_index, older_rows);
    entries
}

fn header_entry(key: &str, kind: &str, count: usize, expanded: bool) -> MailListEntry {
    MailListEntry {
        is_header: true,
        group_key: key.into(),
        group_kind: kind.into(),
        group_count: i32::try_from(count).unwrap_or(i32::MAX),
        expanded,
        show_row: false,
        reveal_row: false,
        email_index: -1,
        email: EmailRow::default(),
    }
}

/// Rows without a section, which stay shown whatever is collapsed.
fn push_flat(entries: &mut Vec<MailListEntry>, display_index: &mut usize, rows: Vec<&EmailRow>) {
    for row in rows {
        entries.push(message_entry(row, *display_index, "", true, false));
        *display_index += 1;
    }
}

/// Starts a list opened further down, offering the rows before. It is a
/// header, which keyboard navigation passes over.
pub(super) fn earlier_entry() -> MailListEntry {
    MailListEntry {
        is_header: true,
        group_key: "earlier".into(),
        group_kind: "earlier".into(),
        group_count: 0,
        expanded: false,
        show_row: false,
        reveal_row: false,
        email_index: -1,
        email: EmailRow::default(),
    }
}

/// Ends a list whose older unread mail is only on the server, or starts one
/// shown oldest first, saying how much. It is a header, which keyboard
/// navigation passes over.
pub(super) fn server_only_entry(count: u32) -> MailListEntry {
    MailListEntry {
        is_header: true,
        group_key: "server-only".into(),
        group_kind: "server-only".into(),
        group_count: i32::try_from(count).unwrap_or(i32::MAX),
        expanded: false,
        show_row: false,
        reveal_row: false,
        email_index: -1,
        email: EmailRow::default(),
    }
}

/// Ends a list of search results whose rows are all here: the search of the
/// servers past them. It is a header, which keyboard navigation passes over.
pub(super) fn server_search_entry() -> MailListEntry {
    MailListEntry {
        is_header: true,
        group_key: "server-search".into(),
        group_kind: "server-search".into(),
        group_count: 0,
        expanded: false,
        show_row: false,
        reveal_row: false,
        email_index: -1,
        email: EmailRow::default(),
    }
}

fn message_entry(
    row: &EmailRow,
    index: usize,
    group_key: &str,
    show_row: bool,
    reveal_row: bool,
) -> MailListEntry {
    MailListEntry {
        is_header: false,
        group_key: group_key.into(),
        group_kind: "".into(),
        group_count: 0,
        expanded: false,
        show_row,
        reveal_row,
        email_index: i32::try_from(index).unwrap_or(i32::MAX),
        email: row.clone(),
    }
}

pub(super) fn same_mail_list_entry(a: &MailListEntry, b: &MailListEntry) -> bool {
    a.is_header == b.is_header
        && a.group_key == b.group_key
        && a.group_kind == b.group_kind
        && a.group_count == b.group_count
        && a.expanded == b.expanded
        && a.show_row == b.show_row
        && a.reveal_row == b.reveal_row
        && a.email_index == b.email_index
        && (a.is_header || same_email_row(&a.email, &b.email))
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum MailListEntryKey {
    Section(slint::SharedString),
    Message(i32),
}

pub(super) fn mail_list_entry_key(entry: &MailListEntry) -> MailListEntryKey {
    if entry.is_header {
        MailListEntryKey::Section(entry.group_key.clone())
    } else {
        MailListEntryKey::Message(entry.email.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, TimeZone};

    fn local_day(year: i32, month: u32, day: u32) -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        Local.from_local_datetime(&naive).single().unwrap()
    }

    #[test]
    fn calendar_boundaries_keep_yesterday_and_last_week_distinct() {
        let now = local_day(2026, 1, 5); // Monday, after a year boundary.
        assert_eq!(date_group(local_day(2026, 1, 5).timestamp_millis(), now).kind, "today");
        assert_eq!(date_group(local_day(2026, 1, 4).timestamp_millis(), now).kind, "yesterday");
        assert_eq!(date_group(local_day(2025, 12, 30).timestamp_millis(), now).kind, "last-week");
        assert_eq!(date_group(local_day(2025, 12, 20).timestamp_millis(), now).kind, "last-month");
        // Earlier years get a section each.
        let last_year = date_group(local_day(2025, 11, 20).timestamp_millis(), now);
        assert_eq!(last_year.key, "ym:2025-11");
        assert_eq!(last_year.kind, "month-11");
        assert_eq!(last_year.parent, Some(("year:2025".into(), "2025".into())));
    }

    #[test]
    fn this_years_older_mail_is_sectioned_by_month() {
        let now = local_day(2026, 9, 30);
        let march = date_group(local_day(2026, 3, 14).timestamp_millis(), now);
        assert_eq!(march.key, "month:2026-03");
        assert_eq!(march.kind, "month-3");
        assert_eq!(date_group(local_day(2026, 8, 2).timestamp_millis(), now).kind, "last-month");
        assert_eq!(date_group(local_day(2026, 1, 1).timestamp_millis(), now).kind, "month-1");
        assert_eq!(date_group(local_day(2019, 6, 1).timestamp_millis(), now).key, "ym:2019-06");
        assert_eq!(date_group(0, now).kind, "unknown");
    }

    #[test]
    fn earlier_years_start_folded_and_open_into_months() {
        let now = local_day(2026, 9, 30);
        let dates = [
            now,
            local_day(2025, 11, 2),
            local_day(2025, 11, 1),
            local_day(2025, 3, 1),
            local_day(2024, 6, 1),
        ];
        let mut messages = vec![crate::mail::fixture_messages()[0].clone(); dates.len()];
        for (index, (message, date)) in messages.iter_mut().zip(dates).enumerate() {
            message.id = index as i32;
            message.date_ms = date.timestamp_millis();
        }
        let rows = messages
            .iter()
            .map(|message| EmailRow { id: message.id, ..Default::default() })
            .collect::<Vec<_>>();
        let mut groups = MailGroupState::default();
        let headers = |groups: &MailGroupState| {
            project_mail_list(&messages, &rows, groups, true, ListOrder::NewestFirst, now)
                .iter()
                .map(|entry| (entry.group_key.to_string(), entry.is_header, entry.group_count))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            headers(&groups),
            [
                ("day:2026-09-30".into(), true, 1),
                ("day:2026-09-30".into(), false, 0),
                ("year:2025".into(), true, 3),
                ("year:2024".into(), true, 1),
            ]
        );
        let (_, expanded) = groups.toggle("year:2025");
        assert!(expanded);
        assert_eq!(
            headers(&groups)[2..],
            [
                ("year:2025".into(), true, 3),
                ("ym:2025-11".into(), true, 2),
                ("ym:2025-03".into(), true, 1),
                ("year:2024".into(), true, 1),
            ]
        );
        for key in mail_group_keys(messages[3].date_ms, now) {
            groups.reveal(&key);
        }
        assert!(!groups.is_collapsed("ym:2025-03"));
        assert!(groups.is_collapsed("ym:2025-11"));
        let (_, expanded) = groups.toggle("year:2025");
        assert!(!expanded);
        assert_eq!(headers(&groups).len(), 4);
    }

    #[test]
    fn fast_reversal_does_not_finish_a_newer_transition() {
        let mut groups = MailGroupState::default();
        let (first, expanded) = groups.toggle("day:2026-01-05");
        assert!(!expanded);
        let (second, expanded) = groups.toggle("day:2026-01-05");
        assert!(expanded);
        assert!(!groups.finish_transition("day:2026-01-05", first));
        assert!(groups.opening.contains("day:2026-01-05"));
        assert!(groups.finish_transition("day:2026-01-05", second));

        let (before_scope_change, _) = groups.toggle("day:2026-01-05");
        groups.clear();
        let (after_scope_change, _) = groups.toggle("day:2026-01-05");
        assert_ne!(before_scope_change, after_scope_change);
        assert!(!groups.finish_transition("day:2026-01-05", before_scope_change));
        assert!(groups.finish_transition("day:2026-01-05", after_scope_change));
    }

    #[test]
    fn collapsed_sections_keep_headers_and_other_messages_in_order() {
        let now = local_day(2026, 1, 5);
        let mut messages = crate::mail::fixture_messages();
        messages.truncate(3);
        messages[0].date_ms = now.timestamp_millis();
        messages[1].date_ms = now.timestamp_millis();
        messages[2].date_ms = local_day(2025, 12, 30).timestamp_millis();
        let rows = messages
            .iter()
            .map(|message| EmailRow { id: message.id, ..Default::default() })
            .collect::<Vec<_>>();
        let today_key = mail_group_key(messages[0].date_ms, now);
        let mut groups = MailGroupState::default();

        let expanded =
            project_mail_list(&messages, &rows, &groups, true, ListOrder::NewestFirst, now);
        assert_eq!(expanded.iter().filter(|entry| entry.is_header).count(), 2);
        assert_eq!(expanded[0].group_count, 2);
        assert_eq!(expanded[1].email_index, 0);
        assert_eq!(expanded[2].email_index, 1);
        assert_eq!(expanded[4].email.id, messages[2].id);

        let (generation, is_open) = groups.toggle(&today_key);
        assert!(!is_open);
        let closing =
            project_mail_list(&messages, &rows, &groups, true, ListOrder::NewestFirst, now);
        assert!(!closing[1].show_row);
        assert_eq!(closing.len(), 5);

        assert!(groups.finish_transition(&today_key, generation));
        let closed =
            project_mail_list(&messages, &rows, &groups, true, ListOrder::NewestFirst, now);
        assert_eq!(closed.len(), 3);
        assert_eq!(closed[0].group_count, 2);
        assert!(!closed[0].expanded);
        assert_eq!(closed[2].email_index, 2);

        groups.reveal(&today_key);
        let revealed =
            project_mail_list(&messages, &rows, &groups, true, ListOrder::NewestFirst, now);
        assert_eq!(revealed.len(), 5);
        assert!(revealed[0].expanded);
        assert!(!revealed[1].reveal_row);

        let reordered_messages = vec![messages[2].clone(), messages[0].clone(), messages[1].clone()];
        let reordered_rows = vec![rows[2].clone(), rows[0].clone(), rows[1].clone()];
        let reordered = project_mail_list(
            &reordered_messages,
            &reordered_rows,
            &groups,
            true,
            ListOrder::NewestFirst,
            now,
        );
        assert_eq!(reordered[1].email.id, messages[0].id);
        assert_eq!(reordered[1].email_index, 0);
        assert_eq!(reordered[4].email.id, messages[2].id);
        assert_eq!(reordered[4].email_index, 2);
    }

    #[test]
    fn ungrouped_mode_ignores_section_state() {
        let now = local_day(2026, 1, 5);
        let mut messages = crate::mail::fixture_messages();
        messages.truncate(2);
        let mut groups = MailGroupState::default();
        groups.toggle(&mail_group_key(messages[0].date_ms, now));
        let rows = messages
            .iter()
            .map(|message| EmailRow { id: message.id, ..Default::default() })
            .collect::<Vec<_>>();
        let entries = project_mail_list(
            &messages,
            &rows,
            &groups,
            false,
            ListOrder::NewestFirst,
            now,
        );
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| !entry.is_header && entry.show_row));
    }

    #[test]
    fn oldest_first_lists_start_with_older_mail_and_end_with_today() {
        let now = local_day(2026, 9, 30);
        // Oldest first, as the list loads them.
        let dates = [
            local_day(2026, 7, 30),
            local_day(2026, 8, 30),
            local_day(2026, 9, 1),
            local_day(2026, 9, 24),
            local_day(2026, 9, 28),
            local_day(2026, 9, 29),
            now,
        ];
        let mut messages = vec![crate::mail::fixture_messages()[0].clone(); dates.len()];
        for (index, (message, date)) in messages.iter_mut().zip(dates).enumerate() {
            message.id = index as i32;
            message.date_ms = date.timestamp_millis();
        }
        let rows = messages
            .iter()
            .map(|message| EmailRow {
                id: message.id,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let entries = project_mail_list(
            &messages,
            &rows,
            &MailGroupState::default(),
            true,
            ListOrder::OldestFirst,
            now,
        );
        let sections = entries
            .iter()
            .filter(|entry| entry.is_header)
            .map(|entry| entry.group_kind.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            sections,
            [
                "month-7",
                "last-month",
                "this-month",
                "last-week",
                "this-week",
                "yesterday",
                "today"
            ]
        );
        // The rows keep the list's order, which keyboard navigation follows.
        let shown = entries
            .iter()
            .filter(|entry| !entry.is_header)
            .map(|entry| (entry.email.id, entry.email_index))
            .collect::<Vec<_>>();
        assert_eq!(
            shown,
            (0..dates.len() as i32)
                .map(|index| (index, index))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn collapsing_every_dated_section_keeps_undated_mail_in_a_flat_tail() {
        let now = local_day(2026, 9, 30);
        let dates = [
            now.timestamp_millis(),
            local_day(2026, 9, 29).timestamp_millis(),
            local_day(2026, 9, 28).timestamp_millis(),
            local_day(2026, 9, 24).timestamp_millis(),
            local_day(2026, 9, 1).timestamp_millis(),
            local_day(2026, 8, 30).timestamp_millis(),
            local_day(2026, 7, 30).timestamp_millis(),
            0,
        ];
        let mut messages = vec![crate::mail::fixture_messages()[0].clone(); dates.len()];
        let mut groups = MailGroupState::default();
        for (index, (message, date)) in messages.iter_mut().zip(dates).enumerate() {
            message.id = index as i32;
            message.date_ms = date;
            // Include stale collapse state for older months as well.
            let key = mail_group_key(date, now);
            let (generation, _) = groups.toggle(&key);
            groups.finish_transition(&key, generation);
        }
        let rows = messages
            .iter()
            .map(|message| EmailRow {
                id: message.id,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let entries =
            project_mail_list(&messages, &rows, &groups, true, ListOrder::NewestFirst, now);
        assert_eq!(entries.len(), 8);
        assert!(
            entries[..7]
                .iter()
                .all(|entry| entry.is_header && !entry.expanded)
        );
        let undated = &entries[7];
        assert!(!undated.is_header);
        assert!(undated.show_row);
        assert!(!undated.reveal_row);
        assert!(undated.group_key.is_empty());
        assert_eq!(undated.email.id, 7);
        assert_eq!(undated.email_index, 7);

        groups.clear();
        let expanded =
            project_mail_list(&messages, &rows, &groups, true, ListOrder::NewestFirst, now);
        assert_eq!(expanded.iter().filter(|entry| entry.is_header).count(), 7);
        assert_eq!(
            expanded.iter().filter(|entry| !entry.is_header).count(),
            dates.len()
        );
    }
}
