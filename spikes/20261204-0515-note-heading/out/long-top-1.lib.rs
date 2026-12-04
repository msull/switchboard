//! A small reminders list.

/// A reminder with a title and a completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub title: String,
    pub done: bool,
}

impl Reminder {
    /// Handles a tap on the row's done control, marking the reminder done.
    pub fn tap_done(&mut self) {
        self.done = true;
    }
}

/// Adds a reminder with a trimmed title; an empty title is refused with an error.
pub fn add_reminder(list: &mut Vec<Reminder>, title: &str) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("reminder title must not be empty".to_string());
    }
    list.push(Reminder {
        title: title.to_string(),
        done: false,
    });
    Ok(())
}

/// Returns the reminders in insertion order.
pub fn list_reminders(list: &[Reminder]) -> &[Reminder] {
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_reminder_trims_and_stores_title() {
        let mut list = Vec::new();
        add_reminder(&mut list, "  buy milk  ").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "buy milk");
        assert!(!list[0].done);
        assert!(add_reminder(&mut list, "   ").is_err());
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn list_reminders_keeps_insertion_order() {
        let mut list = Vec::new();
        add_reminder(&mut list, "first").unwrap();
        add_reminder(&mut list, "second").unwrap();
        add_reminder(&mut list, "third").unwrap();
        let titles: Vec<&str> = list_reminders(&list)
            .iter()
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(titles, ["first", "second", "third"]);
    }

    #[test]
    fn reminder_done_tap_marks_it_done() {
        let mut list = Vec::new();
        add_reminder(&mut list, "water plants").unwrap();
        assert!(!list[0].done);
        list[0].tap_done();
        assert!(list[0].done);
    }
}
