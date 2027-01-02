use super::*;
use crate::dns::Service as Named;
use crate::fetching::serve::{Asked as Request, Reply, Server};

fn asked(user: &str, server: &str) -> Asked {
    Asked {
        user: user.into(),
        password: "secret".into(),
        server: server.into(),
    }
}

fn none(_: &str) -> Vec<Named> {
    Vec::new()
}

/// What `connect` gives, as where it is signed in or why not.
fn tried(asked: &Asked, srv: &dyn Fn(&str) -> Vec<Named>) -> Result<String, Refused> {
    match connect_with(asked, srv) {
        Ok(connected) => Ok(connected.principal.to_string()),
        Err(error) => Err(error
            .downcast::<Refused>()
            .expect("a reason the user can act on")),
    }
}

fn says(principal: &str) -> Reply {
    let mut reply = Reply::ok(format!(
        "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat><d:prop>\
         <d:current-user-principal><d:href>{principal}</d:href></d:current-user-principal>\
         </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"
    ));
    reply.status = 207;
    reply
}

/// A server that has calendars at `path`, for the right password.
fn server(hosts: &[&str], host: &'static str, path: &'static str) -> Server {
    let server = Server::start(hosts);
    server.handle(move |asked| {
        if asked.host != host {
            return None;
        }
        // ana:secret and ana@example.com:secret
        let known = [
            "Basic YW5hOnNlY3JldA==",
            "Basic YW5hQGV4YW1wbGUuY29tOnNlY3JldA==",
        ];
        match asked.path.as_str() {
            "/.well-known/caldav" => Some(Reply::redirect(path)),
            at if at == path => Some(match asked.header("authorization") {
                Some(said) if known.contains(&said) => says("/principals/ana/"),
                _ => Reply::status(401),
            }),
            _ => None,
        }
    });
    server
}

#[test]
fn the_domain_of_an_address_says_where_its_calendars_are() {
    let server = server(&["example.com"], "example.com", "/remote.php/dav/");
    let found = tried(&asked("ana@example.com", ""), &none);
    assert_eq!(found.unwrap(), "https://example.com/principals/ana/");
    // The password waited until it was known where it goes.
    let signed_in = server.signed_in();
    assert!(signed_in[..signed_in.len() - 1].iter().all(Option::is_none));
}

#[test]
fn a_server_is_typed_with_its_path_or_without() {
    let _server = server(&["dav.example.org"], "dav.example.org", "/dav/");
    for typed in [
        "dav.example.org",
        "https://dav.example.org/",
        "dav.example.org/dav/",
    ] {
        let found = tried(&asked("ana", typed), &none);
        assert_eq!(
            found.unwrap(),
            "https://dav.example.org/principals/ana/",
            "{typed}"
        );
    }
    for typed in [
        "http://dav.example.org",
        "ftp://x.org",
        "dav example",
        "a@dav.example.org",
    ] {
        assert_eq!(
            tried(&asked("ana", typed), &none),
            Err(Refused::NoServer),
            "{typed}"
        );
    }
    assert_eq!(tried(&asked("ana", ""), &none), Err(Refused::NoAddress));
}

#[test]
fn a_wrong_password_is_said_and_no_other_place_is_tried_with_it() {
    let server = server(&["dav.example.org"], "dav.example.org", "/dav/");
    let wrong = Asked {
        password: "other".into(),
        ..asked("ana", "dav.example.org/dav/")
    };
    assert_eq!(tried(&wrong, &none), Err(Refused::Password));
    assert!(
        server
            .asked()
            .iter()
            .all(|asked| asked == "dav.example.org/dav/")
    );
}

#[test]
fn a_server_of_someone_else_is_named_and_gets_no_password() {
    let server = server(
        &["example.com", "dav.hosting.net"],
        "dav.hosting.net",
        "/dav/",
    );
    let named = |_: &str| {
        vec![Named {
            host: "dav.hosting.net".into(),
            port: 443,
        }]
    };
    let elsewhere = Err(Refused::Elsewhere("dav.hosting.net".into()));
    assert_eq!(tried(&asked("ana@example.com", ""), &named), elsewhere);
    server.reply(
        "example.com/.well-known/caldav",
        Reply::redirect("https://dav.hosting.net/dav/"),
    );
    assert_eq!(tried(&asked("ana@example.com", ""), &none), elsewhere);
    // Nor one that the server typed leads to.
    assert_eq!(
        tried(&asked("ana@example.com", "example.com"), &none),
        elsewhere
    );
    let theirs = |asked: &Request| asked.host == "dav.hosting.net";
    let got = |asked: Request| asked.header("authorization").is_some();
    assert!(!server.log().into_iter().filter(theirs).any(got));
    // Typed, it is the user's choice.
    assert!(tried(&asked("ana@example.com", "dav.hosting.net"), &none).is_ok());
}

#[test]
fn a_server_without_calendars_is_not_found() {
    let server = Server::start(&["example.com"]);
    server.handle(|_| Some(Reply::ok("<html>Welcome</html>")));
    let found = tried(&asked("ana@example.com", ""), &none);
    assert_eq!(found, Err(Refused::NotFound));
}

#[test]
fn a_password_is_kept_and_forgotten_with_its_account() {
    let connected = |user: &str| Connected {
        user: user.into(),
        password: "secret".into(),
        principal: Url::parse("https://example.com/principals/ana/").unwrap(),
    };
    let account = connected("ana@example.com").save(&[]).unwrap().account;
    assert_eq!(account.service, Service::CalDav);
    assert!(saved(&account).is_ok());
    // The same person there again.
    let known = std::slice::from_ref(&account);
    let again = connected("Ana@example.com").save(known).unwrap();
    assert_eq!(again.account.id, account.id);
    // Some servers have one page for everyone: another name is another account.
    let other = connected("leo@example.com").save(known).unwrap().account;
    assert_ne!(other.id, account.id);
    crate::calendar::signin::forget(&other.id).unwrap();
    assert!(saved(&account).is_ok());
    crate::calendar::signin::forget(&account.id).unwrap();
    assert!(saved(&account).err().unwrap().is::<SignedOut>());
}

#[test]
fn a_sign_in_that_is_not_wanted_leaves_the_keychain_as_it_was() {
    let connected = |password: &str| Connected {
        user: "zoe@example.com".into(),
        password: password.into(),
        principal: Url::parse("https://example.com/principals/zoe/").unwrap(),
    };
    let kept = |account: &Account| {
        let user = keychain_user(&account.id).unwrap();
        crate::secret_store::load(KEYCHAIN_SERVICE, &user).ok()
    };
    let new = connected("first").save(&[]).unwrap();
    let account = new.account.clone();
    new.undo().unwrap();
    assert_eq!(kept(&account), None);
    // Signed in to again, the account keeps the password it had.
    let first = connected("first").save(&[]).unwrap().account;
    let known = std::slice::from_ref(&first);
    let second = connected("second").save(known).unwrap();
    assert_eq!(kept(&first).as_deref(), Some("second"));
    second.undo().unwrap();
    assert_eq!(kept(&first).as_deref(), Some("first"));
    // One saved since is not touched.
    let second = connected("second").save(known).unwrap();
    connected("third").save(known).unwrap();
    second.undo().unwrap();
    assert_eq!(kept(&first).as_deref(), Some("third"));
    crate::calendar::signin::forget(&first.id).unwrap();
}
