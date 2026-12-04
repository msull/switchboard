/// A reminder with a title and a completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub title: String,
    pub done: bool,
}

/// Adds a reminder with a trimmed title; an empty title is refused.
pub fn add_reminder(list: &mut Vec<Reminder>, title: &str) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("reminder title cannot be empty".to_string());
    }
    list.push(Reminder {
        title: title.to_string(),
        done: false,
    });
    Ok(())
}

/// Returns all reminders in insertion order.
pub fn list_reminders(list: &[Reminder]) -> &[Reminder] {
    list
}

/// Marks the reminder at `index` as done; errors if no such reminder exists.
pub fn mark_done(list: &mut [Reminder], index: usize) -> Result<(), String> {
    match list.get_mut(index) {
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
    fn add_reminder_stores_trimmed_title() {
        let mut list = Vec::new();
        add_reminder(&mut list, "  buy milk  ").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "buy milk");
        assert!(!list[0].done);
        assert!(add_reminder(&mut list, "   ").is_err());
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn list_reminders_returns_insertion_order() {
        let mut list = Vec::new();
        for title in ["first", "second", "third"] {
            add_reminder(&mut list, title).unwrap();
        }
        let titles: Vec<&str> = list_reminders(&list)
            .iter()
            .map(|r| r.title.as_str())
            .collect();
        assert_eq!(titles, ["first", "second", "third"]);
    }

    #[test]
    fn reminder_done_tap_marks_it_done() {
        let mut list = Vec::new();
        add_reminder(&mut list, "pay rent").unwrap();
        assert!(!list[0].done);
        mark_done(&mut list, 0).unwrap();
        assert!(list[0].done);
        assert!(mark_done(&mut list, 5).is_err());
    }
}
