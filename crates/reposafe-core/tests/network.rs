use std::time::{Duration, Instant};

use reposafe_core::fixture::{Fixture, Hang, TEST_LIMIT, git, refused_url, server, within};
use reposafe_core::{Git, Network, NetworkOptions, RemoteState};

fn network(timeout: Duration, per_host_limit: usize) -> Network {
    Network::new(
        Git::detect().unwrap(),
        NetworkOptions {
            timeout,
            per_host_limit,
            ..NetworkOptions::default()
        },
    )
}

#[test]
fn reachable_server_reports_every_ref_with_peeled_commits() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let repo = fx.repo("app");
        git(&repo, &["tag", "-a", "-m", "release", "v1"]);
        git(&repo, &["push", "-q", "origin", "v1"]);
        let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        let tag = git(&repo, &["rev-parse", "v1"]).trim().to_string();
        let bare = fx.remotes.join("app.git");

        let status = network(Duration::from_secs(15), 4).status(&server().url(&bare));
        assert_eq!(status.state, RemoteState::Reachable, "{:?}", status.message);
        let refs: Vec<(&str, &str, Option<&str>)> = status
            .refs
            .iter()
            .map(|r| (r.name.as_str(), r.oid.as_str(), r.peeled.as_deref()))
            .collect();
        assert_eq!(
            refs,
            vec![
                ("HEAD", head.as_str(), None),
                ("refs/heads/main", head.as_str(), None),
                ("refs/tags/v1", tag.as_str(), Some(head.as_str())),
            ]
        );
    });
}

#[test]
fn each_url_is_asked_once() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        fx.repo("app");
        let bare = fx.remotes.join("app.git");
        let net = network(Duration::from_secs(15), 4);
        let url = server().url(&bare);
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (net, url) = (net.clone(), url.clone());
                std::thread::spawn(move || net.status(&url).state)
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), RemoteState::Reachable);
        }
        assert_eq!(net.status(&url).state, RemoteState::Reachable);
        assert_eq!(server().ref_requests(&bare), 1);
    });
}

#[test]
fn server_asking_for_a_password_refuses_authentication() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        fx.repo("app");
        let url = server().private_url(&fx.remotes.join("app.git"));
        let status = network(Duration::from_secs(15), 4).status(&url);
        assert_eq!(
            status.state,
            RemoteState::AuthRefused,
            "{:?}",
            status.message
        );
    });
}

#[test]
fn closed_port_is_unreachable() {
    within(TEST_LIMIT, || {
        let status = network(Duration::from_secs(15), 4).status(&refused_url());
        assert_eq!(
            status.state,
            RemoteState::Unreachable,
            "{:?}",
            status.message
        );
    });
}

#[test]
fn deleted_server_repo_is_not_found() {
    within(TEST_LIMIT, || {
        let fx = Fixture::new();
        let url = server().url(&fx.remotes.join("deleted.git"));
        let status = network(Duration::from_secs(15), 4).status(&url);
        assert_eq!(status.state, RemoteState::NotFound, "{:?}", status.message);
    });
}

#[test]
fn silent_server_times_out_as_unreachable() {
    within(TEST_LIMIT, || {
        let hang = Hang::new();
        let start = Instant::now();
        let status = network(Duration::from_millis(800), 4).status(&format!("{}x.git", hang.base));
        assert_eq!(status.state, RemoteState::Unreachable);
        assert!(
            status
                .message
                .as_deref()
                .unwrap_or("")
                .contains("timed out"),
            "{:?}",
            status.message
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        // Every process the call started is gone, so nothing holds the connection open.
        let gone = Instant::now() + Duration::from_secs(5);
        while hang.open_now() > 0 && Instant::now() < gone {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(hang.open_now(), 0, "a process outlived the timeout");
    });
}

#[test]
fn calls_to_one_host_respect_the_limit() {
    within(TEST_LIMIT, || {
        let hang = Hang::new();
        let net = network(Duration::from_millis(1000), 2);
        let start = Instant::now();
        let threads: Vec<_> = (0..6)
            .map(|i| {
                let net = net.clone();
                let url = format!("{}repo{i}.git", hang.base);
                std::thread::spawn(move || net.status(&url).state)
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), RemoteState::Unreachable);
        }
        assert_eq!(hang.most_at_once(), 2);
        assert!(
            start.elapsed() >= Duration::from_millis(2900),
            "{:?}",
            start.elapsed()
        );
    });
}

#[test]
fn the_per_host_limit_covers_every_port_of_a_host() {
    within(TEST_LIMIT, || {
        let (a, b) = (Hang::new(), Hang::new());
        let net = network(Duration::from_millis(1000), 1);
        let start = Instant::now();
        let threads: Vec<_> = [&a, &b]
            .iter()
            .map(|hang| {
                let (net, url) = (net.clone(), format!("{}x.git", hang.base));
                std::thread::spawn(move || net.status(&url).state)
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), RemoteState::Unreachable);
        }
        // Both servers are on 127.0.0.1, so their calls ran one after the other.
        assert!(
            start.elapsed() >= Duration::from_millis(1900),
            "{:?}",
            start.elapsed()
        );
    });
}

#[test]
fn a_timeout_too_long_for_the_clock_is_an_error_not_a_panic() {
    within(Duration::from_secs(20), || {
        let hang = Hang::new();
        let status = network(Duration::MAX, 4).status(&format!("{}x.git", hang.base));
        assert_eq!(status.state, RemoteState::Unreachable);
        let message = status.message.as_deref().unwrap_or("");
        assert!(message.contains("timeout"), "{message}");
    });
}
