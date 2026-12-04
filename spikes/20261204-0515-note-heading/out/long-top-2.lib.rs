//! A small in-memory reminders list.

/// A reminder with a title and a completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    /// The trimmed, non-empty title.
    pub title: String,
    /// Whether the reminder has been completed.
    pub done: bool,
}

impl Reminder {
    /// Marks this reminder as done when its row is tapped.
    pub fn tap_done(&mut self) {
        self.done = true;
    }
}

/// Appends a reminder with the trimmed title, refusing empty titles.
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
    fn add_reminder_trims_title_and_refuses_empty() {
        let mut list = Vec::new();
        add_reminder(&mut list, "  buy milk  ").unwrap();
        assert_eq!(
            list,
            vec![Reminder {
                title: "buy milk".to_string(),
                done: false,
            }]
        );
        assert!(add_reminder(&mut list, "   ").is_err());
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn list_reminders_returns_insertion_order() {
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
