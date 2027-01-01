//! What a client key used: asked of the running server, or read from its published database.

#![allow(dead_code)] // each test target reads its own part of these

use std::thread;
use std::time::{Duration, Instant};

use super::super::http::get;
use super::super::{CLIENT_KEY, WAIT};
use super::Service;

/// The management key that [`Service::managed`] sets.
const MANAGER: &str = "fixture-service-manager";

/// The management key the configuration `text` sets, empty when it sets none.
pub(super) fn management_key(text: &str) -> String {
    // A configuration that does not parse is the subject of its test.
    let document = serde_yaml_ng::from_str::<serde_json::Value>(text).unwrap_or_default();
    document["management"]["secret-key"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

impl Service {
    /// Gives a configuration without a management key one, for a test that reads the live
    /// counts. Before the first start.
    pub fn managed(mut self) -> Service {
        if self.manager.is_empty() {
            let text = self.config_text() + &format!("\nmanagement: {{secret-key: {MANAGER}}}\n");
            std::fs::write(&self.config, text).unwrap();
            self.manager = MANAGER.to_owned();
        }
        self
    }

    /// What the client key `key` used, in the unit of its limit, as the running server has it.
    pub fn used(&self, key: &str) -> u64 {
        assert!(self.child.is_some(), "the server has ended: read saved_used");
        let id = self.client_key(key).id;
        let reply = get(self.port, "/admin/v0/usage/client-keys", &self.manager);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let body = reply.json();
        let listed = body["client_keys"].as_array().unwrap();
        let entry = listed.iter().find(|entry| entry["id"] == id.as_str());
        let entry = entry.unwrap_or_else(|| panic!("{id} is not listed: {body}"));
        match entry["cost_usd"]["used"].as_str() {
            // Dollars with nine decimal places, so the digits are the nano-dollars.
            Some(dollars) => dollars.replace('.', "").parse().unwrap(),
            None => entry["tokens"]["used"].as_u64().unwrap_or(0),
        }
    }

    /// What the published database says the client key `key` used, for a test about saving.
    pub fn saved_used(&self, key: &str) -> u64 {
        let image = ck_quota::Store::load(&self.published()).unwrap();
        image.get(&self.client_key(key).id).map_or(0, |record| record.used)
    }

    fn limit_less(&self, key: &str, used: u64) -> u64 {
        let limit = self.client_key(key).limit.expect("a limit");
        let ck_config::LimitAmount::Tokens(tokens) = limit.amount else {
            panic!("expected a token limit")
        };
        tokens.saturating_sub(used)
    }

    /// The limit of `key` less what [`Service::used`] says.
    pub fn remaining_of(&self, key: &str) -> u64 {
        self.limit_less(key, self.used(key))
    }

    pub fn remaining(&self) -> u64 {
        self.remaining_of(CLIENT_KEY)
    }

    /// [`Service::remaining`] as the published database has it, for a test about saving.
    pub fn saved_remaining(&self) -> u64 {
        self.limit_less(CLIENT_KEY, self.saved_used(CLIENT_KEY))
    }

    /// Waits until [`Service::remaining`] is `remaining`.
    pub fn wait_remaining(&self, remaining: u64) {
        self.wait_left(remaining, Service::remaining);
    }

    /// Waits until [`Service::saved_remaining`] is `remaining`.
    pub fn wait_saved_remaining(&self, remaining: u64) {
        self.wait_left(remaining, Service::saved_remaining);
    }

    fn wait_left(&self, remaining: u64, left: fn(&Service) -> u64) {
        let deadline = Instant::now() + WAIT;
        while left(self) != remaining {
            assert!(
                Instant::now() < deadline,
                "remaining never became {remaining}:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}
