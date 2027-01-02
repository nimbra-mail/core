//! Making and deleting whole calendars, the same way at each provider. None of them takes a
//! name of ours for a new calendar, so asking twice would make two: it is asked for once, and
//! looked for when the answer got lost.

use anyhow::Result;
use serde_json::Value;

use super::{Calendar, Gone, NotAllowed, Provider, Service, Unsure, deleted, one_line, twice};

impl Service {
    /// The most characters it takes in a calendar's name. Only Zoho says how many.
    pub fn longest_calendar_name(self) -> usize {
        match self {
            Service::Zoho => 50,
            Service::Google | Service::Microsoft | Service::CalDav => 250,
        }
    }
}

/// Makes the calendar `name` with `ask`, whose answer says its id. `Unsure` when it may be
/// there and cannot be told from another.
pub(super) fn make(
    provider: &dyn Provider,
    name: &str,
    ask: impl FnOnce() -> Result<Value>,
    id: impl Fn(&Value) -> Option<String>,
) -> Result<Calendar> {
    let before = provider.calendars()?;
    let made = match ask() {
        Ok(answer) => id(&answer),
        Err(error) if error.is::<Unsure>() => None,
        Err(error) => return Err(error),
    };
    // Read back: only the list says its colour and what can be done with it.
    let now = provider.calendars().map_err(|_| Unsure)?;
    let is_new = |calendar: &Calendar| match &made {
        Some(id) => calendar.id == *id,
        None => {
            calendar.name == one_line(name) && !before.iter().any(|known| known.id == calendar.id)
        }
    };
    let mut new = now.into_iter().filter(is_new);
    match (new.next(), new.next()) {
        (Some(calendar), None) => Ok(calendar),
        _ => Err(Unsure.into()),
    }
}

/// Deletes `calendar` with `ask`, once it is known to be one that may be: `NotAllowed`
/// otherwise, and `Gone` when the account does not have it anymore.
pub(super) fn delete(
    provider: &dyn Provider,
    calendar: &str,
    ask: impl Fn() -> Result<Value>,
) -> Result<()> {
    let known = provider.calendars()?;
    let now = known
        .iter()
        .find(|known| known.id == calendar)
        .ok_or(Gone)?;
    if !now.deletable {
        return Err(NotAllowed.into());
    }
    deleted(twice(ask))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::calendar::SignInAgain;
    use crate::calendar::api::for_tests;
    use crate::calendar::{google::Google, microsoft::Microsoft, zoho::Zoho};
    use crate::fetching::serve::{Asked, Reply, Server};

    fn provider(service: Service) -> Box<dyn Provider> {
        let api = for_tests(service);
        match service {
            Service::Google => Box::new(Google(api)),
            Service::Microsoft => Box::new(Microsoft(api)),
            Service::Zoho => Box::new(Zoho(api, Default::default())),
            Service::CalDav => unreachable!("it has tests of its own"),
        }
    }

    const SERVICES: [Service; 3] = [Service::Google, Service::Microsoft, Service::Zoho];

    const HOSTS: [&str; 3] = [
        "www.googleapis.com",
        "graph.microsoft.com",
        "calendar.zoho.com",
    ];

    /// The user's calendar `name`, as each provider lists it.
    fn listed(service: Service, id: &str, name: &str, primary: bool) -> Value {
        match service {
            Service::Google => json!({
                "id": id, "summary": name, "accessRole": "owner", "primary": primary,
                "dataOwner": if primary { Value::Null } else { json!("Ana@example.com") },
            }),
            Service::Microsoft => json!({
                "id": id, "name": name, "canEdit": true, "isDefaultCalendar": primary,
                "isRemovable": !primary, "isSharedWithMe": false,
                "owner": {"address": "ana@example.com"},
            }),
            Service::Zoho => json!({
                "uid": id, "name": name, "privilege": "owner", "isdefault": primary,
                "category": "own", "caltype": "own",
            }),
            Service::CalDav => Value::Null,
        }
    }

    fn list(service: Service, calendars: &[Value]) -> Reply {
        let name = match service {
            Service::Google => "items",
            Service::Microsoft => "value",
            Service::Zoho | Service::CalDav => "calendars",
        };
        Reply::json(200, &json!({name: calendars}))
    }

    fn made(service: Service) -> Value {
        match service {
            Service::Google => json!({"id": "new", "summary": "Studio"}),
            Service::Microsoft => json!({"id": "new", "name": "Studio"}),
            Service::Zoho => json!({"calendars": [{"uid": "new", "name": "Studio"}]}),
            Service::CalDav => Value::Null,
        }
    }

    fn changes(server: &Server) -> Vec<Asked> {
        let mut log = server.log();
        log.retain(|asked| asked.method != "GET");
        log
    }

    /// A server that has one calendar, and a second one of the name asked for before.
    /// `answer` is what it says to the first change, done or not (`does`).
    fn server(
        service: Service,
        does: bool,
        answer: impl Fn() -> Reply + Send + Sync + 'static,
    ) -> Server {
        let server = Server::start(&HOSTS);
        let there = Arc::new(Mutex::new(vec![
            listed(service, "main", "Ana", true),
            listed(service, "old", "Studio", false),
        ]));
        server.handle(move |asked| {
            let mut there = there.lock().unwrap();
            match asked.method.as_str() {
                "GET" => return Some(list(service, &there)),
                "POST" if does => there.push(listed(service, "new", "Studio", false)),
                "DELETE" if does => {
                    let before = there.len();
                    there.retain(|calendar| calendar["id"] != "old" && calendar["uid"] != "old");
                    if there.len() == before {
                        return Some(Reply::status(404));
                    }
                }
                _ => {}
            }
            Some(answer())
        });
        server
    }

    #[test]
    fn a_calendar_is_made_as_each_provider_asks() {
        for service in SERVICES {
            let server = server(service, true, move || Reply::json(200, &made(service)));
            let calendar = provider(service).create_calendar("Studio").unwrap();
            assert_eq!(
                (calendar.id.as_str(), calendar.name.as_str()),
                ("new", "Studio")
            );
            assert!(calendar.deletable && calendar.writable && !calendar.primary);
            let changes = changes(&server);
            assert_eq!(changes.len(), 1);
            let asked = &changes[0];
            assert_eq!(asked.method, "POST");
            match service {
                Service::Google => {
                    assert_eq!(asked.path, "/calendar/v3/calendars");
                    assert_eq!(asked.json(), json!({"summary": "Studio"}));
                }
                Service::Microsoft => {
                    assert_eq!(asked.path, "/v1.0/me/calendars");
                    assert_eq!(asked.json(), json!({"name": "Studio"}));
                }
                Service::CalDav => unreachable!(),
                Service::Zoho => {
                    let url = url::Url::parse(&format!("https://x{}", asked.path)).unwrap();
                    assert_eq!(url.path(), "/api/v1/calendars");
                    let (key, data) = url.query_pairs().next().unwrap();
                    assert_eq!(key, "calendarData");
                    let data: Value = serde_json::from_str(&data).unwrap();
                    assert_eq!(data["name"], "Studio");
                    assert!(crate::calendar::color(data["color"].as_str().unwrap()).is_some());
                }
            }
        }
    }

    #[test]
    fn a_calendar_whose_answer_got_lost_is_never_made_twice() {
        for service in SERVICES {
            // Made: it is found, and not taken for the older one of that name.
            let there = server(service, true, || Reply::status(502));
            let calendar = provider(service).create_calendar("Studio").unwrap();
            assert_eq!(calendar.id, "new");
            assert_eq!(changes(&there).len(), 1);
            // An answer without its id is one that got lost.
            let there = server(service, true, || Reply::ok(""));
            assert_eq!(
                provider(service).create_calendar("Studio").unwrap().id,
                "new"
            );
            assert_eq!(changes(&there).len(), 1);
            // Not to be seen: it may still come, so nobody says that it was not made.
            let there = server(service, false, || Reply::status(502));
            let error = provider(service).create_calendar("Studio").unwrap_err();
            assert!(error.is::<Unsure>(), "{error:#}");
            assert_eq!(changes(&there).len(), 1);
        }
    }

    #[test]
    fn a_calendar_of_the_users_is_deleted_and_never_their_main_one() {
        for service in SERVICES {
            let there = server(service, true, || Reply::ok(""));
            let provider = provider(service);
            for main in ["main", "primary"] {
                assert!(provider.delete_calendar(main).is_err(), "{main}");
            }
            assert!(changes(&there).is_empty());
            provider.delete_calendar("old").unwrap();
            let changes = changes(&there);
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].method, "DELETE");
            assert!(changes[0].path.ends_with("/calendars/old"));
            assert!(provider.delete_calendar("old").unwrap_err().is::<Gone>());
        }
    }

    #[test]
    fn a_calendar_deleted_whose_answer_got_lost_is_deleted() {
        for service in SERVICES {
            let there = server(service, true, || Reply::status(502));
            provider(service).delete_calendar("old").unwrap();
            assert_eq!(changes(&there).len(), 2);
        }
    }

    #[test]
    fn only_what_the_user_owns_can_be_deleted() {
        let of = |service, mut change: Box<dyn FnMut(&mut Value)>| {
            let server = Server::start(&HOSTS);
            let mut one = listed(service, "c", "Team", false);
            change(&mut one);
            server.handle(move |_| Some(list(service, std::slice::from_ref(&one))));
            let provider = provider(service);
            let deletable = provider.calendars().unwrap()[0].deletable;
            let deleted = provider.delete_calendar("c");
            assert_eq!(deleted.is_ok(), deletable);
            deletable
        };
        use Service::{Google, Microsoft, Zoho};
        for service in SERVICES {
            assert!(of(service, Box::new(|_| {})));
        }
        // An owner's rights are not enough at Google: one person alone can delete it.
        assert!(!of(
            Google,
            Box::new(|c| c["dataOwner"] = json!("leo@example.com"))
        ));
        assert!(!of(Google, Box::new(|c| c["dataOwner"] = Value::Null)));
        assert!(!of(
            Microsoft,
            Box::new(|c| c["isRemovable"] = json!(false))
        ));
        assert!(!of(
            Microsoft,
            Box::new(|c| c["isSharedWithMe"] = json!(true))
        ));
        assert!(!of(
            Microsoft,
            Box::new(|c| c["owner"]["address"] = json!("leo@example.com"))
        ));
        assert!(!of(Zoho, Box::new(|c| c["privilege"] = json!("delegate"))));
        assert!(!of(Zoho, Box::new(|c| c["category"] = json!("group"))));
    }

    #[test]
    fn a_sign_in_from_before_says_it_has_to_be_done_again() {
        let google = json!({"error": {"code": 403, "status": "PERMISSION_DENIED",
            "errors": [{"reason": "insufficientPermissions"}]}});
        let zoho = json!({"error": [{"message": "INVALID_OAUTHSCOPE"}]});
        let refusals = [
            (Service::Google, 403, google),
            (Service::Zoho, 401, zoho.clone()),
            (Service::Zoho, 400, zoho),
        ];
        for (service, status, said) in refusals {
            let there = server(service, false, move || Reply::json(status, &said));
            let provider = provider(service);
            let refused = [
                provider.create_calendar("Studio").map(drop),
                provider.delete_calendar("old"),
            ];
            for refused in refused {
                assert!(refused.unwrap_err().is::<SignInAgain>(), "{service:?}");
            }
            assert_eq!(changes(&there).len(), 2);
            // What it could do, it still can.
            assert_eq!(provider.calendars().unwrap().len(), 2);
        }
        // Refused for another reason, signing in again would change nothing.
        let _there = server(Service::Google, false, || Reply::status(403));
        let refused = provider(Service::Google).delete_calendar("old");
        assert!(refused.unwrap_err().is::<NotAllowed>());
    }

    #[test]
    fn a_name_zoho_has_no_room_for_is_not_sent() {
        let there = server(Service::Zoho, true, || Reply::ok(""));
        assert!(
            provider(Service::Zoho)
                .create_calendar(&"é".repeat(51))
                .is_err()
        );
        assert!(changes(&there).is_empty());
    }
}
