/// A single reminder with a title and completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    /// The reminder text, trimmed of surrounding whitespace.
    pub title: String,
    /// Whether the reminder has been completed.
    pub done: bool,
}

/// Appends a reminder with the trimmed `title`; empty titles are refused.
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

/// Handles the done tap on the row at `index`, setting its `done` flag to true.
pub fn mark_done(reminders: &mut [Reminder], index: usize) -> Result<(), String> {
    match reminders.get_mut(index) {
        Some(reminder) => {
            reminder.done = true;
            Ok(())
        }
        None => Err(format!("no reminder at index {index}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_trims_title_and_refuses_empty() {
        let mut reminders = Vec::new();
        add_reminder(&mut reminders, "  buy milk  ").unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!(reminders[0].title, "buy milk");
        assert!(!reminders[0].done);

        assert!(add_reminder(&mut reminders, "   ").is_err());
        assert_eq!(reminders.len(), 1);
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
        add_reminder(&mut reminders, "call mom").unwrap();

        mark_done(&mut reminders, 1).unwrap();
        assert!(!reminders[0].done);
        assert!(reminders[1].done);

        assert!(mark_done(&mut reminders, 5).is_err());
    }
}
