/// A single reminder with a title and completion state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub title: String,
    pub done: bool,
}

/// Adds a reminder with a trimmed title; empty titles are refused.
pub fn add_reminder(reminders: &mut Vec<Reminder>, title: &str) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("title must not be empty".to_string());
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

/// Marks the reminder at `index` (its row) as done.
pub fn reminder_done_tap(reminders: &mut [Reminder], index: usize) -> Result<(), String> {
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
        assert!(add_reminder(&mut reminders, "  buy milk  ").is_ok());
        assert_eq!(
            reminders,
            vec![Reminder {
                title: "buy milk".to_string(),
                done: false,
            }]
        );
        assert_eq!(
            add_reminder(&mut reminders, "   "),
            Err("title must not be empty".to_string())
        );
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
        add_reminder(&mut reminders, "a").unwrap();
        add_reminder(&mut reminders, "b").unwrap();
        assert!(reminder_done_tap(&mut reminders, 1).is_ok());
        assert!(!reminders[0].done);
        assert!(reminders[1].done);
        assert!(reminder_done_tap(&mut reminders, 5).is_err());
    }
}
