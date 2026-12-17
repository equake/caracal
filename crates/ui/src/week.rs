//! The editor of a weekly schedule.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use nvr_device::{Edit, Group, Span, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{Main, PeriodRow, Schedule, Texts, details};

pub type Week = [Vec<Span>; 7];

const MIDNIGHT: u16 = 24 * 60;

/// What the user has so far. Nothing reaches the device before it is saved.
#[derive(Default)]
pub struct Draft {
    old: Week,
    new: Week,
    /// Periods that fit in a day.
    limit: usize,
    /// The one on screen.
    day: usize,
    /// Those to choose from, in minutes since midnight.
    times: Vec<u16>,
}

impl Draft {
    fn new(week: &Week, limit: usize) -> Self {
        let used = week.iter().flatten().flat_map(|s| [s.from, s.to]);
        let times: BTreeSet<u16> = (0..=MIDNIGHT).step_by(15).chain(used).collect();
        Self {
            old: week.clone(),
            new: week.clone(),
            limit,
            day: 0,
            times: times.into_iter().collect(),
        }
    }

    /// What to save, unless it makes no sense.
    pub fn week(&self) -> Option<Week> {
        let mut week = self.new.clone();
        for day in &mut week {
            if day.len() > self.limit || day.iter().any(|s| s.from >= s.to) {
                return None;
            }
            day.sort_by_key(|s| s.from);
        }
        Some(week)
    }

    /// After the others, if there is time left.
    fn add(&mut self) {
        let day = &mut self.new[self.day];
        if day.len() < self.limit {
            let end = day.iter().map(|s| s.to).max().unwrap_or(0);
            let from = if end < MIDNIGHT { end } else { 0 };
            day.push(Span { from, to: MIDNIGHT, always: true, motion: true, sensor: true });
        }
    }

    fn set(&mut self, i: usize, row: &PeriodRow) {
        let time = |i: i32| self.times.get(usize::try_from(i).ok()?).copied();
        let (Some(from), Some(to)) = (time(row.from), time(row.to)) else { return };
        let Some(span) = self.new[self.day].get_mut(i) else { return };
        (span.from, span.to) = (from, to);
        // It may tell more than what is shown.
        if kind(span) != row.kind {
            (span.always, span.motion, span.sensor) = match row.kind {
                0 => (true, true, true),
                1 => (false, true, false),
                2 => (false, false, true),
                _ => (false, true, true),
            };
        }
    }

    fn copy(&mut self, days: impl Iterator<Item = usize>) {
        let day = self.new[self.day].clone();
        for to in days {
            self.new[to].clone_from(&day);
        }
    }

    fn rows(&self) -> Vec<PeriodRow> {
        let time = |t: u16| self.times.binary_search(&t).map_or(-1, |i| i as i32);
        let row = |s: &Span| PeriodRow { from: time(s.from), to: time(s.to), kind: kind(s) };
        self.new[self.day].iter().map(row).collect()
    }
}

/// Position in the list of what to record.
fn kind(span: &Span) -> i32 {
    match (span.always, span.motion, span.sensor) {
        (true, _, _) => 0,
        (_, true, false) => 1,
        (_, false, true) => 2,
        _ => 3,
    }
}

/// Lets the user edit any schedule in what the device told.
pub fn attach<T: 'static>(window: &Main, told: Rc<RefCell<(T, Vec<Group>)>>) -> Rc<RefCell<Draft>> {
    let draft = Rc::new(RefCell::new(Draft::default()));
    let editor = window.global::<Schedule>();
    editor.on_open({
        let (weak, draft) = (window.as_weak(), draft.clone());
        move |group, item| {
            let Some(window) = weak.upgrade() else { return };
            let told = told.borrow();
            let group = usize::try_from(group).ok().and_then(|i| told.1.get(i));
            let item = usize::try_from(item).ok().and_then(|i| group?.items.get(i));
            let Some(item) = item else { return };
            let (Value::Week(week), Some(Edit::Week(limit))) = (&item.value, &item.edit) else {
                return;
            };
            *draft.borrow_mut() = Draft::new(week, *limit);
            let draft = draft.borrow();
            let editor = window.global::<Schedule>();
            let times = draft.times.iter().map(|t| details::clock(*t).into());
            editor.set_times(ModelRc::new(VecModel::from_iter(times)));
            show(&window, &draft);
        }
    });
    let edit = |change: fn(&mut Draft, i32)| {
        let (weak, draft) = (window.as_weak(), draft.clone());
        move |n| {
            let Some(window) = weak.upgrade() else { return };
            change(&mut draft.borrow_mut(), n);
            show(&window, &draft.borrow());
        }
    };
    editor.on_select(edit(|draft, day| draft.day = day.clamp(0, 6) as usize));
    let add = edit(|draft, _| draft.add());
    editor.on_add(move || add(0));
    editor.on_remove(edit(|draft, i| {
        let day = &mut draft.new[draft.day];
        if usize::try_from(i).is_ok_and(|i| i < day.len()) {
            day.remove(i as usize);
        }
    }));
    let everywhere = edit(|draft, _| draft.copy(0..7));
    editor.on_copy_to_all(move || everywhere(0));
    let workdays = edit(|draft, _| draft.copy(1..6));
    editor.on_copy_to_workdays(move || workdays(0));
    editor.on_set({
        let (weak, draft) = (window.as_weak(), draft.clone());
        move |i, row| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(i) = usize::try_from(i) else { return };
            draft.borrow_mut().set(i, &row);
            show(&window, &draft.borrow());
        }
    });
    draft
}

fn show(window: &Main, draft: &Draft) {
    let (editor, texts) = (window.global::<Schedule>(), window.global::<Texts>());
    let rows = draft.rows();
    let old = editor.get_periods();
    if old.row_count() == rows.len() {
        // So that the lists the user is touching stay.
        for (i, row) in rows.into_iter().enumerate() {
            old.set_row_data(i, row);
        }
    } else {
        editor.set_periods(ModelRc::new(VecModel::from(rows)));
    }
    editor.set_day(draft.day as i32);
    editor.set_full(draft.new[draft.day].len() >= draft.limit);
    let week = draft.week();
    editor.set_possible(week.is_some());
    editor.set_changed(week.as_ref().is_some_and(|w| *w != draft.old));
    editor.set_text(week.map(|w| details::week(&texts, &w).into()).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits() {
        let span = |from, to, always| Span { from, to, always, motion: false, sensor: true };
        let mut week = Week::default();
        week[0] = vec![span(0, 487, true)];
        let mut draft = Draft::new(&week, 3);
        assert_eq!(draft.week(), Some(week.clone()));
        assert!(draft.times.contains(&487), "not in steps of 15 minutes");

        // It does not become "always, also on motion" by itself.
        let row = draft.rows().remove(0);
        draft.set(0, &row);
        assert_eq!(draft.new, week);
        draft.set(0, &PeriodRow { kind: 1, ..row });
        assert!(draft.new[0][0].motion);
        assert_eq!((draft.new[0][0].always, draft.new[0][0].sensor), (false, false));

        draft.add();
        assert_eq!((draft.new[0][1].from, draft.new[0][1].to), (487, MIDNIGHT));
        draft.add();
        draft.add();
        assert_eq!(draft.new[0].len(), 3, "no more than the device takes");
        assert_eq!(draft.week().unwrap()[0][2].from, 487, "in order");

        let rows = draft.rows();
        draft.set(0, &PeriodRow { from: rows[0].to, to: rows[0].from, ..rows[0].clone() });
        assert_eq!(draft.week(), None, "it ends before it starts");
        draft.set(0, &PeriodRow { from: -1, ..rows[0].clone() });
        draft.set(9, &rows[0]);
        draft.set(0, &rows[0]);
        draft.copy(1..6);
        let week = draft.week().unwrap();
        assert!(week[1..6].iter().all(|d| *d == week[0]));
        assert!(week[6].is_empty());
    }
}
