/// A single reminder with a title and completion flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub title: String,
    pub done: bool,
}

/// Adds a reminder with a trimmed, non-empty title; returns an error string if the title is empty.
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
    fn add_trims_title_and_stores_undone_reminder() {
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
            Err("reminder title must not be empty".to_string())
        );
        assert_eq!(reminders.len(), 1);
    }

    #[test]
    fn list_returns_reminders_in_insertion_order() {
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
}
