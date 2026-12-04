/// A reminder with a trimmed title and a completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    /// The reminder's title, trimmed and non-empty.
    pub title: String,
    /// Whether the reminder has been completed.
    pub done: bool,
}

impl Reminder {
    /// Handles the row's `done` tap by setting `done` to true.
    pub fn mark_done(&mut self) {
        self.done = true;
    }
}

/// Adds a reminder with a trimmed title, refusing empty titles with an error.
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
        assert!(add_reminder(&mut reminders, "   ").is_err());
        assert!(reminders.is_empty());

        add_reminder(&mut reminders, "  buy milk  ").unwrap();
        assert_eq!(
            reminders,
            vec![Reminder {
                title: "buy milk".to_string(),
                done: false,
            }]
        );
    }

    #[test]
    fn list_returns_insertion_order() {
        let mut reminders = Vec::new();
        add_reminder(&mut reminders, "first").unwrap();
        add_reminder(&mut reminders, "second").unwrap();
        add_reminder(&mut reminders, "third").unwrap();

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

        reminders[0].mark_done();
        assert!(reminders[0].done);
    }
}
