//! A minimal reminders list.

/// A single reminder with a title and a completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub title: String,
    pub done: bool,
}

impl Reminder {
    /// Handles the row's `done` tap by marking the reminder as done.
    pub fn tap_done(&mut self) {
        self.done = true;
    }
}

/// Adds a reminder with a trimmed title; empty titles are refused with an error.
pub fn add_reminder(reminders: &mut Vec<Reminder>, title: &str) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("reminder title must not be empty".to_string());
    }
    reminders.push(Reminder {
        title: title.to_string(),
        done: false,
    });
    Ok(())
}

/// Returns all reminders in insertion order.
pub fn list_reminders(reminders: &[Reminder]) -> &[Reminder] {
    reminders
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_trims_title_and_refuses_empty() {
        let mut reminders = Vec::new();
        add_reminder(&mut reminders, "  buy milk  ").unwrap();
        assert_eq!(
            reminders,
            vec![Reminder {
                title: "buy milk".to_string(),
                done: false,
            }]
        );
        assert!(add_reminder(&mut reminders, "   ").is_err());
        assert_eq!(reminders.len(), 1);
    }

    #[test]
    fn list_returns_insertion_order() {
        let mut reminders = Vec::new();
        for title in ["first", "second", "third"] {
            add_reminder(&mut reminders, title).unwrap();
        }
        let titles: Vec<&str> = list_reminders(&reminders)
            .iter()
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(titles, ["first", "second", "third"]);
    }

    #[test]
    fn reminder_done_tap_marks_it_done() {
        let mut reminders = Vec::new();
        add_reminder(&mut reminders, "water plants").unwrap();
        assert!(!reminders[0].done);
        reminders[0].tap_done();
        assert!(reminders[0].done);
    }
}
