// SPDX-License-Identifier: GPL-3.0-only
//! Pure, platform-independent fixed-radio channel verification and nl80211
//! `GET_INTERFACE` parsing for `-F` (`fixed_radio`) startup.
//!
//! When `-F` is enabled, another interface on the same wiphy (such as a P2P GO,
//! an IBSS cell, or an already-associated station) is expected to hold the
//! target frequency. Issuing a redundant `NL80211_CMD_SET_WIPHY` (`20_NOHT`) on
//! the passive monitor interface is unnecessary and can disturb an active
//! wide-channel station context; conversely, silently continuing when the
//! actual frequency is unknown or mismatched risks running on the wrong channel.

const NLA_TYPE_MASK: u16 = 0x3fff;
const NL80211_ATTR_WIPHY: u16 = 1;
const NL80211_ATTR_IFINDEX: u16 = 3;
const NL80211_ATTR_WIPHY_FREQ: u16 = 38;
const NL80211_ATTR_MLO_LINKS: u16 = 312;

/// Parsed channel-relevant fields from one `NL80211_CMD_GET_INTERFACE` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceChannel {
    pub ifindex: u32,
    pub wiphy: u32,
    pub freq_mhz: Option<u32>,
    pub mlo_freqs_mhz: Vec<u32>,
}

/// Channel state of the monitor interface and all sibling interfaces sharing
/// the same wiphy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WiphyChannelState {
    pub monitor_freq_mhz: Option<u32>,
    pub sibling_freqs_mhz: Vec<u32>,
}

/// Decision made for `fixed_radio` when channel tuning can be skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedChannelDecision {
    /// The monitor interface itself already reports the expected frequency.
    SkipMonitorAlreadyOnChannel,
    /// A sibling interface on the same wiphy holds the expected frequency
    /// (takes precedence over a stale/default monitor chandef).
    SkipHeldBySibling,
}

/// Action returned by [`decide_fixed_radio_channel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedChannelAction {
    /// Leave the radio untouched; the monitor or a sibling holds the channel.
    Skip(FixedChannelDecision),
    /// No sibling interface on the wiphy currently holds a channel, so tuning
    /// the standalone monitor interface once will not disturb another vif.
    TuneMonitor,
}

/// Safe refusal reason in `fixed_radio` mode (never issues `set_channel`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixedChannelRejection {
    /// At least one sibling interface on the same wiphy holds a different
    /// frequency, and neither the monitor nor any sibling holds `expected`.
    SiblingWrongChannel {
        expected: u32,
        sibling_freqs: Vec<u32>,
    },
    /// The wiphy/interface state could not be queried (an active sibling may
    /// exist, so we must not issue `set_channel`).
    QueryFailed,
}

/// Outcome of channel setup for both fixed-radio and normal modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelSetupOutcome {
    Tuned,
    Skipped(FixedChannelDecision),
}

/// Error from channel setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelSetupError<E> {
    FixedChannelRejected(FixedChannelRejection),
    SetChannelFailed(E),
}

/// Pure policy for `-F` (`fixed_radio`):
/// - Skip tuning if the monitor itself already reports `expected_freq_mhz`.
/// - Skip tuning if any sibling interface on the same wiphy holds
///   `expected_freq_mhz` (even when the monitor carries a stale default
///   chandef from before the sibling joined).
/// - Tune the standalone monitor once if no sibling interface on the wiphy
///   holds any channel.
/// - Refuse safely (do NOT tune and do NOT continue) if an active sibling holds
///   a different frequency or if the channel query failed.
pub fn decide_fixed_radio_channel(
    expected_freq_mhz: u32,
    state: Result<WiphyChannelState, ()>,
) -> Result<FixedChannelAction, FixedChannelRejection> {
    let state = state.map_err(|()| FixedChannelRejection::QueryFailed)?;
    if state.monitor_freq_mhz == Some(expected_freq_mhz) {
        return Ok(FixedChannelAction::Skip(
            FixedChannelDecision::SkipMonitorAlreadyOnChannel,
        ));
    }
    if state.sibling_freqs_mhz.contains(&expected_freq_mhz) {
        return Ok(FixedChannelAction::Skip(
            FixedChannelDecision::SkipHeldBySibling,
        ));
    }
    if state.sibling_freqs_mhz.is_empty() {
        return Ok(FixedChannelAction::TuneMonitor);
    }
    Err(FixedChannelRejection::SiblingWrongChannel {
        expected: expected_freq_mhz,
        sibling_freqs: state.sibling_freqs_mhz,
    })
}

/// Executes channel configuration using injected query and tune closures so
/// `open_links`'s behavior can be verified against a simulated backend.
pub fn configure_channel_with<Q, S, E>(
    fixed_radio: bool,
    expected_freq_mhz: u32,
    query: Q,
    set_channel: S,
) -> Result<ChannelSetupOutcome, ChannelSetupError<E>>
where
    Q: FnOnce() -> Result<WiphyChannelState, ()>,
    S: FnOnce(u32) -> Result<(), E>,
{
    if fixed_radio {
        match decide_fixed_radio_channel(expected_freq_mhz, query())
            .map_err(ChannelSetupError::FixedChannelRejected)?
        {
            FixedChannelAction::Skip(decision) => Ok(ChannelSetupOutcome::Skipped(decision)),
            FixedChannelAction::TuneMonitor => {
                set_channel(expected_freq_mhz).map_err(ChannelSetupError::SetChannelFailed)?;
                Ok(ChannelSetupOutcome::Tuned)
            }
        }
    } else {
        set_channel(expected_freq_mhz).map_err(ChannelSetupError::SetChannelFailed)?;
        Ok(ChannelSetupOutcome::Tuned)
    }
}

/// Parse one generic-netlink `NL80211_CMD_GET_INTERFACE` payload (starting at
/// the 4-byte `genlmsghdr`).
pub fn parse_nl80211_interface_info(genl_payload: &[u8]) -> Option<InterfaceChannel> {
    if genl_payload.len() < 4 {
        return None;
    }
    let mut wiphy = None;
    let mut ifindex = None;
    let mut freq = None;
    let mut mlo_freqs_mhz = Vec::new();

    for (kind, value) in iter_nlattrs(&genl_payload[4..]) {
        match kind {
            NL80211_ATTR_WIPHY => wiphy = as_u32(value),
            NL80211_ATTR_IFINDEX => ifindex = as_u32(value),
            NL80211_ATTR_WIPHY_FREQ => freq = as_u32(value),
            NL80211_ATTR_MLO_LINKS => {
                for (_, link) in iter_nlattrs(value) {
                    for (lk_kind, lk_val) in iter_nlattrs(link) {
                        if lk_kind == NL80211_ATTR_WIPHY_FREQ {
                            if let Some(f) = as_u32(lk_val) {
                                if !mlo_freqs_mhz.contains(&f) {
                                    mlo_freqs_mhz.push(f);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Some(InterfaceChannel {
        ifindex: ifindex?,
        wiphy: wiphy?,
        freq_mhz: freq,
        mlo_freqs_mhz,
    })
}

/// Group parsed `GET_INTERFACE` entries by the monitor interface's wiphy.
/// Interfaces belonging to other wiphys (e.g., a second USB Wi-Fi card) are
/// ignored.
pub fn collect_wiphy_channel_state(
    monitor_ifindex: u32,
    interfaces: &[InterfaceChannel],
) -> Option<WiphyChannelState> {
    let monitor = interfaces.iter().find(|i| i.ifindex == monitor_ifindex)?;
    let mut sibling_freqs_mhz = Vec::new();
    for iface in interfaces {
        if iface.wiphy == monitor.wiphy && iface.ifindex != monitor_ifindex {
            for f in iface
                .freq_mhz
                .into_iter()
                .chain(iface.mlo_freqs_mhz.iter().copied())
            {
                if !sibling_freqs_mhz.contains(&f) {
                    sibling_freqs_mhz.push(f);
                }
            }
        }
    }
    let monitor_freq_mhz = monitor
        .freq_mhz
        .or_else(|| (monitor.mlo_freqs_mhz.len() == 1).then(|| monitor.mlo_freqs_mhz[0]));
    Some(WiphyChannelState {
        monitor_freq_mhz,
        sibling_freqs_mhz,
    })
}

fn iter_nlattrs(mut buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if buf.len() < 4 {
            return None;
        }
        let len = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
        let kind = u16::from_ne_bytes([buf[2], buf[3]]) & NLA_TYPE_MASK;
        if len < 4 || len > buf.len() {
            buf = &[];
            return None;
        }
        let value = &buf[4..len];
        let aligned = (len + 3) & !3;
        buf = if aligned <= buf.len() {
            &buf[aligned..]
        } else {
            &[]
        };
        Some((kind, value))
    })
}

fn as_u32(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.try_into().ok()?;
    Some(u32::from_ne_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn push_nlattr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) {
        let len = (4 + value.len()) as u16;
        buf.extend_from_slice(&len.to_ne_bytes());
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(value);
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    fn build_get_interface_msg(
        wiphy: u32,
        ifindex: u32,
        freq_mhz: Option<u32>,
        mlo_freqs_mhz: &[u32],
    ) -> Vec<u8> {
        let mut payload = vec![5, 1, 0, 0]; // NL80211_CMD_GET_INTERFACE, ver 1
        push_nlattr(&mut payload, NL80211_ATTR_WIPHY, &wiphy.to_ne_bytes());
        push_nlattr(&mut payload, NL80211_ATTR_IFINDEX, &ifindex.to_ne_bytes());
        if let Some(f) = freq_mhz {
            push_nlattr(&mut payload, NL80211_ATTR_WIPHY_FREQ, &f.to_ne_bytes());
        }
        if !mlo_freqs_mhz.is_empty() {
            let mut links = Vec::new();
            for (idx, &mf) in mlo_freqs_mhz.iter().enumerate() {
                let mut inner_link = Vec::new();
                push_nlattr(&mut inner_link, NL80211_ATTR_WIPHY_FREQ, &mf.to_ne_bytes());
                push_nlattr(&mut links, ((idx as u16) + 1) | 0x8000, &inner_link);
            }
            push_nlattr(&mut payload, NL80211_ATTR_MLO_LINKS | 0x8000, &links);
        }
        payload
    }

    #[test]
    fn fixed_radio_skips_tune_when_sibling_holds_expected_channel() {
        let tune_calls = Cell::new(0u32);
        let outcome = configure_channel_with(
            true,
            5745,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: None,
                    sibling_freqs_mhz: vec![5745],
                })
            },
            |_| {
                tune_calls.set(tune_calls.get() + 1);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(
            outcome,
            Ok(ChannelSetupOutcome::Skipped(
                FixedChannelDecision::SkipHeldBySibling
            ))
        );
        assert_eq!(tune_calls.get(), 0);
    }

    #[test]
    fn fixed_radio_skips_tune_when_monitor_already_on_channel() {
        let tune_calls = Cell::new(0u32);
        let outcome = configure_channel_with(
            true,
            2437,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: Some(2437),
                    sibling_freqs_mhz: vec![],
                })
            },
            |_| {
                tune_calls.set(tune_calls.get() + 1);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(
            outcome,
            Ok(ChannelSetupOutcome::Skipped(
                FixedChannelDecision::SkipMonitorAlreadyOnChannel
            ))
        );
        assert_eq!(tune_calls.get(), 0);
    }

    #[test]
    fn fixed_radio_tunes_standalone_monitor_when_no_sibling_holds_channel() {
        let tuned_to = Cell::new(0u32);
        let outcome = configure_channel_with(
            true,
            5745,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: None,
                    sibling_freqs_mhz: vec![],
                })
            },
            |freq| {
                tuned_to.set(freq);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(outcome, Ok(ChannelSetupOutcome::Tuned));
        assert_eq!(tuned_to.get(), 5745);

        // Stale default monitor chandef with no sibling also tunes once.
        tuned_to.set(0);
        let stale = configure_channel_with(
            true,
            5745,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: Some(2412),
                    sibling_freqs_mhz: vec![],
                })
            },
            |freq| {
                tuned_to.set(freq);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(stale, Ok(ChannelSetupOutcome::Tuned));
        assert_eq!(tuned_to.get(), 5745);

        // Tune failure propagates instead of silently running on the wrong channel.
        let failed = configure_channel_with(
            true,
            5745,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: None,
                    sibling_freqs_mhz: vec![],
                })
            },
            |_| Err("EBUSY"),
        );
        assert_eq!(failed, Err(ChannelSetupError::SetChannelFailed("EBUSY")));
    }

    #[test]
    fn fixed_radio_refuses_safely_when_sibling_on_different_channel() {
        let tune_calls = Cell::new(0u32);
        let outcome = configure_channel_with(
            true,
            5745,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: None,
                    sibling_freqs_mhz: vec![2437, 5220],
                })
            },
            |_| {
                tune_calls.set(tune_calls.get() + 1);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(
            outcome,
            Err(ChannelSetupError::FixedChannelRejected(
                FixedChannelRejection::SiblingWrongChannel {
                    expected: 5745,
                    sibling_freqs: vec![2437, 5220],
                }
            ))
        );
        assert_eq!(tune_calls.get(), 0);
    }

    #[test]
    fn fixed_radio_prefers_matching_sibling_over_stale_monitor_chandef() {
        let tune_calls = Cell::new(0u32);
        let outcome = configure_channel_with(
            true,
            5745,
            || {
                Ok(WiphyChannelState {
                    monitor_freq_mhz: Some(2437),
                    sibling_freqs_mhz: vec![5745],
                })
            },
            |_| {
                tune_calls.set(tune_calls.get() + 1);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(
            outcome,
            Ok(ChannelSetupOutcome::Skipped(
                FixedChannelDecision::SkipHeldBySibling
            ))
        );
        assert_eq!(tune_calls.get(), 0);
    }

    #[test]
    fn fixed_radio_refuses_safely_when_query_fails() {
        let tune_calls = Cell::new(0u32);
        let outcome = configure_channel_with(
            true,
            5745,
            || Err(()),
            |_| {
                tune_calls.set(tune_calls.get() + 1);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(
            outcome,
            Err(ChannelSetupError::FixedChannelRejected(
                FixedChannelRejection::QueryFailed
            ))
        );
        assert_eq!(tune_calls.get(), 0);
    }

    #[test]
    fn non_fixed_radio_still_calls_set_channel() {
        let tuned_to = Cell::new(0u32);
        let outcome = configure_channel_with(
            false,
            5745,
            || panic!("query must not run when fixed_radio is false"),
            |freq| {
                tuned_to.set(freq);
                Ok::<(), &'static str>(())
            },
        );
        assert_eq!(outcome, Ok(ChannelSetupOutcome::Tuned));
        assert_eq!(tuned_to.get(), 5745);
    }

    #[test]
    fn parses_nl80211_interfaces_and_filters_by_same_wiphy() {
        let mon = parse_nl80211_interface_info(&build_get_interface_msg(0, 7, None, &[]))
            .expect("monitor");
        let wlan0 = parse_nl80211_interface_info(&build_get_interface_msg(0, 2, Some(2437), &[]))
            .expect("wlan0");
        let other_card =
            parse_nl80211_interface_info(&build_get_interface_msg(1, 9, Some(5745), &[]))
                .expect("other wiphy");
        let mlo_sta =
            parse_nl80211_interface_info(&build_get_interface_msg(0, 3, None, &[2437, 5745]))
                .expect("mlo");

        // Another wiphy holding 5745 must NOT satisfy wiphy 0.
        let without_mlo = collect_wiphy_channel_state(7, &[mon.clone(), wlan0.clone(), other_card])
            .expect("state");
        assert_eq!(without_mlo.monitor_freq_mhz, None);
        assert_eq!(without_mlo.sibling_freqs_mhz, vec![2437]);
        assert!(decide_fixed_radio_channel(5745, Ok(without_mlo)).is_err());

        // Same wiphy MLO sibling holding 5745 on a secondary link DOES satisfy wiphy 0.
        let with_mlo = collect_wiphy_channel_state(7, &[mon, wlan0, mlo_sta]).expect("state");
        assert_eq!(with_mlo.sibling_freqs_mhz, vec![2437, 5745]);
        assert_eq!(
            decide_fixed_radio_channel(5745, Ok(with_mlo)),
            Ok(FixedChannelAction::Skip(
                FixedChannelDecision::SkipHeldBySibling
            ))
        );
    }
}
