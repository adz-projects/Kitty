//! The Google permissions each service needs, and what a sign-in gave.

use std::collections::BTreeSet;

use crate::client::Service;

const PREFIX: &str = "https://www.googleapis.com/auth/";

/// Always asked for: who the account is.
pub const IDENTITY: [&str; 2] = ["openid", "email"];

impl Service {
    /// Its name in settings, permissions and the references a model passes.
    pub fn id(self) -> &'static str {
        match self {
            Service::Gmail => "gmail",
            Service::Drive => "drive",
            Service::Calendar => "calendar",
            Service::Tasks => "tasks",
            Service::Contacts => "contacts",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id)
    }
}

/// What the user chose for an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Access {
    pub write: bool,
    /// Change Drive files Kitty did not make, too. Only with `write`.
    pub all_files: bool,
}

/// The permissions to ask Google for, for `services` under `access`.
pub fn wanted(services: &[Service], access: Access) -> Vec<String> {
    let mut out: Vec<String> = IDENTITY.iter().map(|s| s.to_string()).collect();
    for service in services {
        let names: &[&str] = match (service, access.write) {
            (Service::Gmail, false) => &["gmail.readonly"],
            // Covers reading, drafts, sending, labels and the trash.
            (Service::Gmail, true) => &["gmail.modify"],
            (Service::Drive, true) if access.all_files => &["drive"],
            (Service::Drive, true) => &["drive.readonly", "drive.file"],
            (Service::Drive, false) => &["drive.readonly"],
            // What Google's page for the server lists; with `calendar.events`
            // alone it was seen to work.
            (Service::Calendar, false) => &[
                "calendar.events.readonly",
                "calendar.calendarlist.readonly",
                "calendar.events.freebusy",
            ],
            (Service::Calendar, true) => &["calendar.events"],
            (Service::Tasks, false) => &["tasks.readonly"],
            (Service::Tasks, true) => &["tasks"],
            (Service::Contacts, _) => &["contacts.readonly"],
        };
        out.extend(names.iter().map(|n| format!("{PREFIX}{n}")));
    }
    out
}

/// Whether `granted` lets `service` be read, whichever permission gives it.
pub fn can_read(service: Service, granted: &BTreeSet<String>) -> bool {
    let any: &[&str] = match service {
        Service::Gmail => &["gmail.readonly", "gmail.modify"],
        Service::Drive => &["drive.readonly", "drive"],
        Service::Calendar => &["calendar.events.readonly", "calendar.events"],
        Service::Tasks => &["tasks.readonly", "tasks"],
        Service::Contacts => &["contacts.readonly"],
    };
    has_any(granted, any)
}

/// Whether `granted` lets `service` be changed.
pub fn can_write(service: Service, granted: &BTreeSet<String>) -> bool {
    let any: &[&str] = match service {
        Service::Gmail => &["gmail.modify"],
        Service::Drive => &["drive.file", "drive"],
        Service::Calendar => &["calendar.events"],
        Service::Tasks => &["tasks"],
        Service::Contacts => &[],
    };
    has_any(granted, any)
}

/// Whether `granted` lets Drive files Kitty did not make be changed.
pub fn can_write_all_files(granted: &BTreeSet<String>) -> bool {
    has_any(granted, &["drive"])
}

fn has_any(granted: &BTreeSet<String>, names: &[&str]) -> bool {
    granted
        .iter()
        .filter_map(|g| g.strip_prefix(PREFIX))
        .any(|g| names.contains(&g))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_asked_for_is_what_is_needed() {
        for write in [false, true] {
            for all_files in [false, true] {
                let access = Access { write, all_files };
                for service in Service::ALL {
                    let granted: BTreeSet<String> =
                        wanted(&[service], access).into_iter().collect();
                    assert!(can_read(service, &granted), "{service:?} {access:?}");
                    assert_eq!(
                        can_write(service, &granted),
                        write && service != Service::Contacts,
                        "{service:?} {access:?}"
                    );
                    // And nothing of another service.
                    for other in Service::ALL.into_iter().filter(|o| *o != service) {
                        assert!(!can_read(other, &granted), "{service:?} gave {other:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn changing_every_file_needs_its_own_yes() {
        let has = |a: Access| wanted(&[Service::Drive], a).contains(&format!("{PREFIX}drive"));
        assert!(!has(Access {
            write: true,
            all_files: false
        }));
        assert!(!has(Access {
            write: false,
            all_files: true
        }));
        assert!(has(Access {
            write: true,
            all_files: true
        }));
    }

    #[test]
    fn service_names_round_trip() {
        for s in Service::ALL {
            assert_eq!(Service::from_id(s.id()), Some(s));
        }
        assert_eq!(Service::from_id("chat"), None);
    }
}
