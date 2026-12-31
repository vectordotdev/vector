//! Choice of the address to poll when a host has several.

use std::net::SocketAddr;

/// Picks one of a host's addresses for each session.
///
/// A host can have addresses that the agent does not listen on, such as an IPv6 address for an
/// IPv4-only agent. Failed requests therefore move on to the next address.
#[derive(Debug, Default)]
pub(super) struct AddressSelector {
    /// The address used by the latest session.
    current: Option<SocketAddr>,
    /// Whether to move to another address, at the latest when the next poll starts.
    move_on: bool,
    /// Whether the agent has responded during the current poll. From then on the poll stays on the
    /// same address, because the host's addresses may belong to different agents.
    responded: bool,
    /// The address that responded in the previous poll, if this poll starts on another one.
    fallback: Option<SocketAddr>,
    /// The address that was given up for `fallback`. Moving on continues after it, so that every
    /// address gets its turn.
    resume_after: Option<SocketAddr>,
}

impl AddressSelector {
    /// Starts a poll. Returns whether it has to open a new session to change the address.
    pub(super) fn start_poll(&mut self) -> bool {
        self.fallback = self.current.filter(|_| self.move_on && self.responded);
        self.responded = false;
        self.move_on
    }

    /// The address that the rest of the poll has to use, if the agent has responded.
    pub(super) fn pinned(&self) -> Option<SocketAddr> {
        self.current.filter(|_| self.responded)
    }

    /// Picks the address for a new session from the host's addresses.
    pub(super) fn select(&mut self, addresses: &[SocketAddr]) -> Option<SocketAddr> {
        let selected = if self.move_on {
            next_address(addresses, self.resume_after.take().or(self.current))
        } else {
            self.current
                .filter(|current| addresses.contains(current))
                .or_else(|| addresses.first().copied())
        };
        self.current = selected;
        self.move_on = false;
        selected
    }

    /// Records that the agent responded.
    pub(super) const fn record_response(&mut self) {
        self.responded = true;
    }

    /// Records a failed attempt of a request that has `retries_left` out of `retries`.
    pub(super) const fn record_failure(&mut self, retries_left: u32, retries: u32) {
        if self.responded {
            // An address may only handle some requests, such as those with small responses, so also
            // change it after a request that failed every time. Not if retries are disabled: the
            // next poll could then not come back if the other address does not work.
            self.move_on |= retries_left == 0 && retries > 0;
            return;
        }
        self.move_on = true;
        // Use the last retry for the address that worked in the previous poll. Otherwise a poll
        // that only tries other addresses would report a working agent as down.
        if retries_left == 1
            && let Some(fallback) = self.fallback.take()
        {
            self.resume_after = self.current;
            self.current = Some(fallback);
            self.move_on = false;
        }
    }
}

/// Returns the address after `current`, starting over at the end of the list.
fn next_address(addresses: &[SocketAddr], current: Option<SocketAddr>) -> Option<SocketAddr> {
    let next = addresses
        .iter()
        .position(|address| Some(*address) == current)
        .map_or(0, |position| position + 1);
    addresses.get(next).or_else(|| addresses.first()).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addresses() -> [SocketAddr; 3] {
        ["[::1]:161", "127.0.0.1:161", "10.0.0.1:161"]
            .map(|address| address.parse().expect("address should parse"))
    }

    /// Sends one request that only `working` addresses respond to, and returns the addresses tried.
    fn request(
        selector: &mut AddressSelector,
        retries: u32,
        working: &[SocketAddr],
    ) -> Vec<SocketAddr> {
        let mut tried = Vec::new();
        for retries_left in (0..=retries).rev() {
            let address = selector
                .pinned()
                .or_else(|| selector.select(&addresses()))
                .expect("an address should be selected");
            tried.push(address);
            if working.contains(&address) {
                selector.record_response();
                break;
            }
            selector.record_failure(retries_left, retries);
        }
        tried
    }

    #[test]
    fn keeps_a_working_address() {
        let [first, ..] = addresses();
        let mut selector = AddressSelector::default();
        for _ in 0..2 {
            assert!(!selector.start_poll());
            assert_eq!(request(&mut selector, 1, &[first]), [first]);
        }
    }

    #[test]
    fn moves_through_the_addresses_until_one_responds() {
        let [first, second, third] = addresses();
        let mut selector = AddressSelector::default();
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[third]), [first, second]);
        assert!(selector.start_poll());
        assert_eq!(request(&mut selector, 1, &[third]), [third]);

        // Also without retries, one address per poll.
        let mut selector = AddressSelector::default();
        for expected in [first, second, third, first] {
            selector.start_poll();
            assert_eq!(request(&mut selector, 0, &[]), [expected]);
        }
    }

    #[test]
    fn stays_on_the_address_that_responded() {
        let [first, ..] = addresses();
        let mut selector = AddressSelector::default();
        selector.start_poll();
        request(&mut selector, 1, &[first]);
        assert_eq!(request(&mut selector, 1, &[]), [first, first]);
        assert_eq!(selector.pinned(), Some(first));

        // Without retries, the next poll stays on it too.
        let mut selector = AddressSelector::default();
        selector.start_poll();
        request(&mut selector, 0, &[first]);
        assert_eq!(request(&mut selector, 0, &[]), [first]);
        assert!(!selector.start_poll());
        assert_eq!(request(&mut selector, 0, &[first]), [first]);
    }

    #[test]
    fn returns_to_the_address_that_worked_in_the_previous_poll() {
        let [first, second, third] = addresses();
        let mut selector = AddressSelector::default();
        selector.start_poll();
        request(&mut selector, 1, &[first]);

        // Every poll has a request that fails, and so the next one starts on another address.
        for other in [second, third] {
            request(&mut selector, 1, &[]);
            assert!(selector.start_poll());
            assert_eq!(request(&mut selector, 1, &[first]), [other, first]);
        }

        // Once it stops working, it is no different from the others.
        request(&mut selector, 1, &[]);
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[]), [first, first]);
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[]), [second, third]);
    }

    #[test]
    fn follows_changes_of_the_host() {
        let [first, second, other] = addresses();
        let mut selector = AddressSelector::default();
        assert_eq!(selector.select(&[]), None);
        assert_eq!(selector.select(&[other]), Some(other));
        // The host no longer has the address that was in use.
        assert_eq!(selector.select(&[first, second]), Some(first));
    }
}
