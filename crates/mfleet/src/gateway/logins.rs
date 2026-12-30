//! Logins that clients have started and not finished yet.

use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use crate::cmd::connector::LOGIN_TIMEOUT;

/// How many logins one client may have open. `clients.yml` limits the number
/// of clients, and so the total.
const MAX_PER_CLIENT: usize = 8;

/// ponytail: an expired login stays in memory until the next request about
/// logins. It cannot be used, and the cap limits how many there are.
pub(super) struct PendingLogins<T>(Mutex<Vec<Pending<T>>>);

struct Pending<T> {
    id: String,
    client: String,
    connector: String,
    started: Instant,
    login: T,
}

impl<T> PendingLogins<T> {
    pub(super) fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// Keeps a login for the client that started it. A client over its limit
    /// loses its oldest login, which it has most likely abandoned.
    pub(super) fn insert(
        &self,
        id: String,
        client: String,
        connector: &str,
        now: Instant,
        login: T,
    ) {
        let mut logins = self.unexpired(now);
        let mut own = logins
            .iter()
            .enumerate()
            .filter(|(_, l)| l.client == client);
        let oldest = own.next().map(|(index, _)| index);
        if let Some(oldest) = oldest
            && own.count() + 1 >= MAX_PER_CLIENT
        {
            logins.remove(oldest);
        }
        logins.push(Pending {
            id,
            client,
            connector: connector.to_owned(),
            started: now,
            login,
        });
    }

    /// Removes and returns a login if `check` accepts it, so that only one
    /// request can finish it. After a failed check it stays. None means that
    /// this client has no such login for this connector.
    pub(super) fn take<R, E>(
        &self,
        id: &str,
        client: &str,
        connector: &str,
        now: Instant,
        check: impl FnOnce(&T) -> Result<R, E>,
    ) -> Option<Result<(T, R), E>> {
        let mut logins = self.unexpired(now);
        let index = logins
            .iter()
            .position(|l| l.id == id && l.client == client && l.connector == connector)?;
        let checked = check(&logins.get(index)?.login);
        Some(checked.map(|result| (logins.remove(index).login, result)))
    }

    fn unexpired(&self, now: Instant) -> MutexGuard<'_, Vec<Pending<T>>> {
        let mut logins = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        logins.retain(|login| now.duration_since(login.started) < LOGIN_TIMEOUT);
        logins
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    type Logins = PendingLogins<u32>;

    fn take(logins: &Logins, id: &str, client: &str, connector: &str, now: Instant) -> Option<u32> {
        let taken = logins.take(id, client, connector, now, |_| Ok::<_, ()>(()));
        taken.map(|taken| taken.unwrap().0)
    }

    #[test]
    fn a_login_expires_after_five_minutes() {
        let logins = Logins::new();
        let start = Instant::now();
        logins.insert("a".into(), "one".into(), "mail", start, 1);
        logins.insert("b".into(), "one".into(), "mail", start, 2);
        let almost = start + Duration::from_secs(299);
        assert_eq!(take(&logins, "a", "one", "mail", almost), Some(1));
        let expired = start + Duration::from_secs(300);
        assert_eq!(take(&logins, "b", "one", "mail", expired), None);
        assert!(logins.0.lock().unwrap().is_empty());
    }

    #[test]
    fn only_its_client_can_take_a_login_and_only_once() {
        let logins = Logins::new();
        let now = Instant::now();
        logins.insert("a".into(), "one".into(), "mail", now, 1);
        for (id, client, connector) in [
            ("b", "one", "mail"),
            ("a", "two", "mail"),
            ("a", "one", "calendar"),
        ] {
            assert_eq!(take(&logins, id, client, connector, now), None);
        }
        // A redirect that fails its check does not use the login up.
        let refused = logins.take("a", "one", "mail", now, |_| Err::<(), _>("no"));
        assert_eq!(refused, Some(Err("no")));
        assert_eq!(take(&logins, "a", "one", "mail", now), Some(1));
        assert_eq!(take(&logins, "a", "one", "mail", now), None);
    }

    #[test]
    fn a_client_over_the_limit_loses_only_its_own_oldest_login() {
        let logins = Logins::new();
        let now = Instant::now();
        logins.insert("other".into(), "two".into(), "mail", now, 100);
        for n in 0..=MAX_PER_CLIENT as u32 {
            logins.insert(n.to_string(), "one".into(), "mail", now, n);
        }
        assert_eq!(logins.0.lock().unwrap().len(), MAX_PER_CLIENT + 1);
        assert_eq!(take(&logins, "0", "one", "mail", now), None);
        assert_eq!(take(&logins, "1", "one", "mail", now), Some(1));
        assert_eq!(take(&logins, "other", "two", "mail", now), Some(100));
    }
}
