//! Choice of the address to poll when a host has several.

use std::{collections::HashSet, net::SocketAddr};

/// Picks one of a host's addresses for each session. Every poll starts with a new session.
///
/// A host can have addresses that the agent does not listen on, such as an IPv6 address for an
/// IPv4-only agent. Failed requests therefore move on to the next address. A poll does not repeat
/// an address while there are others left to try.
#[derive(Debug, Default)]
pub(super) struct AddressSelector {
    /// The address used by the latest session.
    current: Option<SocketAddr>,
    /// Whether the next session has to use another address.
    move_on: bool,
    /// Whether the agent has responded during the current poll. From then on the poll stays on the
    /// same address, because the host's addresses may belong to different agents.
    responded: bool,
    /// The addresses used during the current poll.
    tried: HashSet<SocketAddr>,
    /// The latest address that responded, unless a later poll got no response from it.
    last_working: Option<SocketAddr>,
    /// Whether the next attempt is the last one for its request.
    on_last_retry: bool,
    /// The address that was given up for `last_working`. Moving on continues after it, so that
    /// every address gets its turn.
    resume_after: Option<SocketAddr>,
}

impl AddressSelector {
    /// Starts a poll.
    pub(super) fn start_poll(&mut self) {
        self.responded = false;
        self.on_last_retry = false;
        self.tried.clear();
        if !self.move_on {
            self.resume_after = None;
        }
    }

    /// The address that the rest of the poll has to use, if the agent has responded.
    pub(super) fn pinned(&self) -> Option<SocketAddr> {
        self.current.filter(|_| self.responded)
    }

    /// Picks the address for a new session from the host's addresses.
    pub(super) fn select(&mut self, addresses: &[SocketAddr]) -> Option<SocketAddr> {
        let is_available = |address: &SocketAddr| addresses.contains(address);
        let selected = if !self.move_on {
            self.current
                .filter(is_available)
                .or_else(|| addresses.first().copied())
        } else if self.on_last_retry
            && let Some(last_working) = self.last_working.filter(is_available)
        {
            // A poll that only tries other addresses would report a working agent as down.
            self.resume_after = self.current;
            Some(last_working)
        } else {
            let previous = self.resume_after.take().or(self.current);
            self.next_address(addresses, previous)
        };
        self.current = selected;
        self.tried.extend(selected);
        self.move_on = false;
        selected
    }

    /// Returns the first untried address after `previous`, or the one right after it if all of them
    /// have been tried. Starts over at the end of the list.
    fn next_address(
        &self,
        addresses: &[SocketAddr],
        previous: Option<SocketAddr>,
    ) -> Option<SocketAddr> {
        let start = addresses
            .iter()
            .position(|address| Some(*address) == previous)
            .map_or(0, |position| position + 1);
        let (before, after) = addresses.split_at(start);
        let mut in_order = after.iter().chain(before).copied();
        in_order
            .clone()
            .find(|address| !self.tried.contains(address))
            .or_else(|| in_order.next())
    }

    /// Records that the agent responded.
    pub(super) const fn record_response(&mut self) {
        self.responded = true;
        self.last_working = self.current;
    }

    /// Records a failed attempt of a request that has `retries_left` out of `retries`.
    pub(super) fn record_failure(&mut self, retries_left: u32, retries: u32) {
        self.on_last_retry = retries_left == 1;
        if self.responded {
            // An address may only handle some requests, such as those with small responses, so also
            // change it after a request that failed every time. Not if retries are disabled: the
            // next poll could then not come back if the other address does not work.
            self.move_on |= retries_left == 0 && retries > 0;
        } else if self
            .current
            .is_some_and(|current| self.tried.contains(&current))
        {
            self.move_on = true;
            if self.last_working == self.current {
                self.last_working = None;
            }
        }
        // Otherwise the host name could not be resolved, which says nothing about the address.
    }
}

#[cfg(test)]
mod tests {
    use itertools::Itertools as _;

    use super::*;

    fn addresses() -> [SocketAddr; 3] {
        ["[::1]:161", "127.0.0.1:161", "10.0.0.1:161"]
            .map(|address| address.parse().expect("address should parse"))
    }

    /// Sends one request to a host that has the `available` addresses, of which only the `working`
    /// ones respond. Returns the addresses tried.
    fn request_from(
        selector: &mut AddressSelector,
        retries: u32,
        available: &[SocketAddr],
        working: &[SocketAddr],
    ) -> Vec<SocketAddr> {
        let mut tried = Vec::new();
        for retries_left in (0..=retries).rev() {
            if let Some(address) = selector.pinned().or_else(|| {
                // Resolving a name never results in an empty list.
                (!available.is_empty())
                    .then(|| selector.select(available))
                    .flatten()
            }) {
                tried.push(address);
                if working.contains(&address) {
                    selector.record_response();
                    break;
                }
            }
            selector.record_failure(retries_left, retries);
        }
        tried
    }

    /// Sends one request to a host that has all three addresses.
    fn request(
        selector: &mut AddressSelector,
        retries: u32,
        working: &[SocketAddr],
    ) -> Vec<SocketAddr> {
        request_from(selector, retries, &addresses(), working)
    }

    #[test]
    fn keeps_a_working_address() {
        let [first, second, _] = addresses();
        let mut selector = AddressSelector::default();
        for _ in 0..2 {
            selector.start_poll();
            assert_eq!(request(&mut selector, 1, &[first]), [first]);
        }

        // When it stops working, the same poll already tries another one.
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[second]), [first, second]);
    }

    #[test]
    fn moves_through_the_addresses_until_one_responds() {
        let [first, second, third] = addresses();
        let mut selector = AddressSelector::default();
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[third]), [first, second]);
        selector.start_poll();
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
        selector.start_poll();
        assert_eq!(request(&mut selector, 0, &[first]), [first]);
    }

    /// Returns a selector whose next poll starts on the second address, because a request to the
    /// first one failed after another one worked.
    fn after_partial_failure() -> AddressSelector {
        let [first, ..] = addresses();
        let mut selector = AddressSelector::default();
        selector.start_poll();
        request(&mut selector, 1, &[first]);
        request(&mut selector, 1, &[]);
        selector.start_poll();
        selector
    }

    #[test]
    fn returns_to_the_latest_working_address() {
        let [first, second, third] = addresses();
        let mut selector = after_partial_failure();
        assert_eq!(request(&mut selector, 1, &[first]), [second, first]);

        // If requests keep failing, the other addresses take turns.
        request(&mut selector, 1, &[]);
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[first]), [third, first]);

        // An address that was already tried is not repeated, even if it worked before.
        request(&mut selector, 1, &[]);
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[]), [first, second]);
    }

    #[test]
    fn tries_the_other_address_after_a_full_poll() {
        let [first, second, _] = addresses();
        let available = [first, second];
        let mut selector = after_partial_failure();
        let tried = request_from(&mut selector, 1, &available, &[first]);
        assert_eq!(tried, [second, first]);

        // Nothing failed on the first address since, until it stops responding.
        selector.start_poll();
        let tried = request_from(&mut selector, 1, &available, &[second]);
        assert_eq!(tried, [first, second]);
    }

    #[test]
    fn follows_changes_of_the_host() {
        let [first, second, third] = addresses();
        // The latest working address is gone.
        let mut selector = after_partial_failure();
        let tried = request_from(&mut selector, 1, &[second, third], &[third]);
        assert_eq!(tried, [second, third]);

        // The address in use is gone.
        selector.start_poll();
        assert_eq!(selector.select(&[first, second]), Some(first));

        assert_eq!(selector.select(&[]), None);
    }

    #[test]
    fn keeps_the_address_if_the_host_cannot_be_resolved() {
        let [first, ..] = addresses();
        let mut selector = AddressSelector::default();
        selector.start_poll();
        request(&mut selector, 1, &[first]);
        selector.start_poll();
        assert!(request_from(&mut selector, 1, &[], &[]).is_empty());
        selector.start_poll();
        assert_eq!(request(&mut selector, 1, &[first]), [first]);
    }

    /// Runs every sequence of four polls, where in each poll any set of addresses may work and a
    /// second request may fail.
    #[test]
    fn finds_a_working_address_in_every_situation() {
        let addresses = addresses();
        let polls = addresses
            .into_iter()
            .powerset()
            .cartesian_product([false, true])
            .collect_vec();
        for retries in 0..=3 {
            for sequence in (0..4).map(|_| &polls).multi_cartesian_product() {
                let mut selector = AddressSelector::default();
                let mut last_response = None;
                let mut silent_polls = 0;
                for (index, (working, second_fails)) in sequence.iter().enumerate() {
                    selector.start_poll();
                    let tried = request(&mut selector, retries, working);
                    if let Some(address) = selector.pinned() {
                        last_response = Some(address);
                        silent_polls = 0;
                        if *second_fails {
                            request(&mut selector, retries, &[]);
                        }
                        continue;
                    }

                    let context = format_args!("poll {index}, retries {retries}: {sequence:?}");
                    // As many addresses as possible were tried.
                    let attempts = addresses.len().min(retries as usize + 1);
                    assert_eq!(tried.iter().unique().count(), attempts, "{context}");
                    // If the previous poll got a response, the address it came from was tried.
                    if let Some(last) = last_response.take() {
                        assert!(retries == 0 || tried.contains(&last), "{context}");
                    }
                    // An address that keeps working is found within one poll per address.
                    silent_polls += 1;
                    if silent_polls >= addresses.len() {
                        let silent = &sequence[index + 1 - addresses.len()..=index];
                        let missed = addresses.iter().any(|address| {
                            silent.iter().all(|(working, _)| working.contains(address))
                        });
                        assert!(!missed, "{context}");
                    }
                }
            }
        }
    }
}
