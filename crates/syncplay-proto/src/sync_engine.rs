use serde::{Deserialize, Serialize};

use crate::wire::{IgnoringOnTheFly, PingInfo, PlayState, StatePacket};

/// Drift thresholds and slowdown parameters matching official Syncplay defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    pub rewind_threshold: f64,
    pub fastforward_threshold: f64,
    pub slowdown_threshold: f64,
    pub slowdown_reset_threshold: f64,
    pub slowdown_rate: f64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            rewind_threshold: 4.0,
            fastforward_threshold: 5.0,
            slowdown_threshold: 1.5,
            slowdown_reset_threshold: 0.1,
            slowdown_rate: 0.95,
        }
    }
}

/// Estimates round-trip latency and forward playback compensation.
#[derive(Debug, Clone)]
pub struct PingService {
    pub avr_rtt: f64,
    initialized: bool,
    last_server_latency_calc: Option<f64>,
    pub forward_delay: f64,
}

impl Default for PingService {
    fn default() -> Self {
        Self {
            avr_rtt: 0.0,
            initialized: false,
            last_server_latency_calc: None,
            forward_delay: 0.0,
        }
    }
}

impl PingService {
    /// Processes ping fields from an incoming server `State` packet.
    pub fn on_server_ping(&mut self, ping: &PingInfo, now_secs: f64) {
        if let Some(lc) = ping.latency_calculation {
            self.last_server_latency_calc = Some(lc);
        }

        if let Some(client_lc) = ping.client_latency_calculation {
            let rtt = now_secs - client_lc;
            if (0.0..=60.0).contains(&rtt) {
                if !self.initialized {
                    self.avr_rtt = rtt;
                    self.initialized = true;
                } else {
                    self.avr_rtt = self.avr_rtt * 0.85 + rtt * 0.15;
                }
            }
        }

        let sender_delay = ping
            .server_rtt
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|rtt| rtt / 2.0)
            .unwrap_or(0.0);

        self.forward_delay = (self.avr_rtt / 2.0 + sender_delay).clamp(0.0, 5.0);
    }

    /// Builds outbound `PingInfo` echoing the server's `latencyCalculation` token.
    pub fn build_client_ping(&self, now_secs: f64) -> PingInfo {
        PingInfo {
            latency_calculation: self.last_server_latency_calc,
            client_latency_calculation: Some(now_secs),
            client_rtt: Some(self.avr_rtt),
            server_rtt: None,
        }
    }
}

/// Playback actions produced by the sync engine for `mpv` to apply.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncAction {
    SetPaused(bool),
    HardSeek(f64),
    SetSpeed(f64),
}

/// Pure Syncplay synchronization and `ignoringOnTheFly` state machine.
#[derive(Debug, Clone)]
pub struct SyncEngine {
    pub config: SyncConfig,
    pub ping: PingService,
    client_ignore_seq: u32,
    pending_server_ack_seq: Option<u32>,
    is_slowed_down: bool,
    last_known_paused: bool,
    initial_sync_pending: bool,
}

impl SyncEngine {
    pub fn new(config: SyncConfig) -> Self {
        Self {
            config,
            ping: PingService::default(),
            client_ignore_seq: 0,
            pending_server_ack_seq: None,
            is_slowed_down: false,
            last_known_paused: true,
            initial_sync_pending: true,
        }
    }

    /// Resets transient per-connection ignore tokens and arms initial-state snapping
    /// when joining a server or switching rooms.
    pub fn reset_on_connect(&mut self) {
        self.client_ignore_seq = 0;
        self.pending_server_ack_seq = None;
        self.is_slowed_down = false;
        self.initial_sync_pending = true;
    }

    pub fn is_slowed_down(&self) -> bool {
        self.is_slowed_down
    }

    pub fn has_pending_client_ignore(&self) -> bool {
        self.client_ignore_seq > 0
    }

    /// Builds an immediate outbound `State` packet when the local user pauses, unpauses, or seeks.
    pub fn on_local_change(
        &mut self,
        local_pos: f64,
        local_paused: bool,
        do_seek: bool,
        now_secs: f64,
    ) -> StatePacket {
        self.client_ignore_seq = self.client_ignore_seq.wrapping_add(1).max(1);
        self.last_known_paused = local_paused;
        if local_paused || do_seek {
            self.is_slowed_down = false;
        }

        StatePacket {
            ping: Some(self.ping.build_client_ping(now_secs)),
            playstate: Some(PlayState {
                position: Some(local_pos.max(0.0)),
                paused: Some(local_paused),
                do_seek: Some(do_seek),
                set_by: None,
            }),
            ignoring_on_the_fly: Some(IgnoringOnTheFly {
                client: Some(self.client_ignore_seq),
                server: self.pending_server_ack_seq,
            }),
        }
    }

    /// Processes an incoming server `State` packet, returning playback actions for `mpv`
    /// and a heartbeat reply `State` packet to send back to the server.
    pub fn on_server_state(
        &mut self,
        state: &StatePacket,
        local_pos: f64,
        local_paused: bool,
        now_secs: f64,
    ) -> (Vec<SyncAction>, StatePacket) {
        if let Some(ping) = &state.ping {
            self.ping.on_server_ping(ping, now_secs);
        }

        let mut actions = Vec::new();
        let incoming_ignore = state.ignoring_on_the_fly.as_ref();
        let server_force_seq = incoming_ignore.and_then(|i| i.server).filter(|&s| s > 0);
        let echoed_client_seq = incoming_ignore.and_then(|i| i.client);

        let mut reply_ignore = IgnoringOnTheFly::default();

        if let Some(server_seq) = server_force_seq {
            // Server forced state wins over any in-flight client change.
            self.client_ignore_seq = 0;
            self.pending_server_ack_seq = Some(server_seq);
            reply_ignore.server = Some(server_seq);

            if let Some(ps) = &state.playstate {
                self.initial_sync_pending = false;
                let target_paused = ps.paused.unwrap_or(local_paused);
                if target_paused != local_paused {
                    actions.push(SyncAction::SetPaused(target_paused));
                }
                self.last_known_paused = target_paused;

                if let Some(server_pos) = ps.position {
                    let target_pos = self.target_position(server_pos, target_paused);
                    if ps.do_seek.unwrap_or(false) || (local_pos - target_pos).abs() > 0.5 {
                        actions.push(SyncAction::HardSeek(target_pos));
                        if self.is_slowed_down {
                            self.is_slowed_down = false;
                            actions.push(SyncAction::SetSpeed(1.0));
                        }
                    }
                }
            }
        } else if self.client_ignore_seq > 0 {
            if echoed_client_seq == Some(self.client_ignore_seq) {
                self.client_ignore_seq = 0;
            } else {
                reply_ignore.client = Some(self.client_ignore_seq);
            }
            // Suppress stale remote playstate while our local change is in flight.
            self.last_known_paused = local_paused;
        } else {
            // Normal synchronization path.
            self.pending_server_ack_seq = None;
            if let Some(ps) = &state.playstate {
                let force_initial = std::mem::replace(&mut self.initial_sync_pending, false);
                let target_paused = ps.paused.unwrap_or(local_paused);
                if target_paused != local_paused {
                    actions.push(SyncAction::SetPaused(target_paused));
                    if target_paused && self.is_slowed_down {
                        self.is_slowed_down = false;
                        actions.push(SyncAction::SetSpeed(1.0));
                    }
                }
                self.last_known_paused = target_paused;

                if let Some(server_pos) = ps.position {
                    let target_pos = self.target_position(server_pos, target_paused);
                    if ps.do_seek.unwrap_or(false)
                        || (force_initial && (local_pos - target_pos).abs() > 0.5)
                    {
                        actions.push(SyncAction::HardSeek(target_pos));
                        if self.is_slowed_down {
                            self.is_slowed_down = false;
                            actions.push(SyncAction::SetSpeed(1.0));
                        }
                    } else if !target_paused {
                        let diff = local_pos - target_pos;
                        if diff <= -self.config.fastforward_threshold
                            || diff >= self.config.rewind_threshold
                        {
                            actions.push(SyncAction::HardSeek(target_pos));
                            if self.is_slowed_down {
                                self.is_slowed_down = false;
                                actions.push(SyncAction::SetSpeed(1.0));
                            }
                        } else if diff >= self.config.slowdown_threshold {
                            if !self.is_slowed_down {
                                self.is_slowed_down = true;
                                actions.push(SyncAction::SetSpeed(self.config.slowdown_rate));
                            }
                        } else if self.is_slowed_down && diff < self.config.slowdown_reset_threshold
                        {
                            self.is_slowed_down = false;
                            actions.push(SyncAction::SetSpeed(1.0));
                        }
                    } else if (local_pos - target_pos).abs() >= self.config.rewind_threshold {
                        actions.push(SyncAction::HardSeek(target_pos));
                    }
                }
            }
        }

        // Compute the post-action expected playback state for the heartbeat reply.
        let mut reply_pos = local_pos.max(0.0);
        let mut reply_paused = local_paused;
        for action in &actions {
            match *action {
                SyncAction::SetPaused(p) => reply_paused = p,
                SyncAction::HardSeek(pos) => reply_pos = pos.max(0.0),
                SyncAction::SetSpeed(_) => {}
            }
        }

        let ignoring = if reply_ignore.client.is_some() || reply_ignore.server.is_some() {
            Some(reply_ignore)
        } else {
            None
        };

        let reply = StatePacket {
            ping: Some(self.ping.build_client_ping(now_secs)),
            playstate: Some(PlayState {
                position: Some(reply_pos),
                paused: Some(reply_paused),
                do_seek: None,
                set_by: None,
            }),
            ignoring_on_the_fly: ignoring,
        };

        // Clear server ack once echoed in the reply.
        if server_force_seq.is_some() {
            self.pending_server_ack_seq = None;
        }

        (actions, reply)
    }

    fn target_position(&self, server_pos: f64, paused: bool) -> f64 {
        let base = server_pos.max(0.0);
        if paused {
            base
        } else {
            base + self.ping.forward_delay
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_pkt(
        pos: f64,
        paused: bool,
        do_seek: bool,
        client_ignore: Option<u32>,
        server_ignore: Option<u32>,
    ) -> StatePacket {
        StatePacket {
            ping: Some(PingInfo {
                latency_calculation: Some(1000.0),
                ..Default::default()
            }),
            playstate: Some(PlayState {
                position: Some(pos),
                paused: Some(paused),
                do_seek: Some(do_seek),
                set_by: Some("peer".to_string()),
            }),
            ignoring_on_the_fly: if client_ignore.is_some() || server_ignore.is_some() {
                Some(IgnoringOnTheFly {
                    client: client_ignore,
                    server: server_ignore,
                })
            } else {
                None
            },
        }
    }

    #[test]
    fn rtt_moving_average_and_forward_delay() {
        let mut ping = PingService::default();
        ping.on_server_ping(
            &PingInfo {
                latency_calculation: Some(500.0),
                client_latency_calculation: Some(99.90),
                server_rtt: Some(0.04),
                ..Default::default()
            },
            100.0,
        );
        assert!((ping.avr_rtt - 0.10).abs() < 1e-6);
        assert!((ping.forward_delay - 0.07).abs() < 1e-6);

        ping.on_server_ping(
            &PingInfo {
                latency_calculation: Some(501.0),
                client_latency_calculation: Some(100.80),
                server_rtt: Some(0.04),
                ..Default::default()
            },
            101.0,
        );
        // 0.10 * 0.85 + 0.20 * 0.15 = 0.115
        assert!((ping.avr_rtt - 0.115).abs() < 1e-6);
    }

    #[test]
    fn drift_tiers_slowdown_reset_and_hard_seeks() {
        let mut engine = SyncEngine::new(SyncConfig::default());

        // Within threshold -> NoOp
        let (actions, _) =
            engine.on_server_state(&state_pkt(10.0, false, false, None, None), 10.5, false, 1.0);
        assert!(actions.is_empty());

        // 2.0s ahead -> Slowdown 0.95x
        let (actions, _) =
            engine.on_server_state(&state_pkt(10.0, false, false, None, None), 12.0, false, 2.0);
        assert_eq!(actions, vec![SyncAction::SetSpeed(0.95)]);
        assert!(engine.is_slowed_down());

        // Still 0.5s ahead -> stays slowed down
        let (actions, _) =
            engine.on_server_state(&state_pkt(12.0, false, false, None, None), 12.5, false, 3.0);
        assert!(actions.is_empty());

        // Converged < 0.1s -> reset speed to 1.0x
        let (actions, _) = engine.on_server_state(
            &state_pkt(13.0, false, false, None, None),
            13.05,
            false,
            4.0,
        );
        assert_eq!(actions, vec![SyncAction::SetSpeed(1.0)]);
        assert!(!engine.is_slowed_down());

        // 4.5s ahead -> HardSeek rewind
        let (actions, _) =
            engine.on_server_state(&state_pkt(20.0, false, false, None, None), 24.5, false, 5.0);
        assert_eq!(actions, vec![SyncAction::HardSeek(20.0)]);

        // 5.5s behind -> HardSeek fastforward
        let (actions, _) =
            engine.on_server_state(&state_pkt(30.0, false, false, None, None), 24.5, false, 6.0);
        assert_eq!(actions, vec![SyncAction::HardSeek(30.0)]);
    }

    #[test]
    fn ignoring_on_the_fly_suppresses_echo_and_honors_server_override() {
        let mut engine = SyncEngine::new(SyncConfig::default());

        let local_pkt = engine.on_local_change(50.0, false, true, 10.0);
        assert!(engine.has_pending_client_ignore());
        assert_eq!(
            local_pkt.ignoring_on_the_fly.as_ref().unwrap().client,
            Some(1)
        );

        // Stale server packet arrives without matching ack -> suppressed
        let (actions, reply) =
            engine.on_server_state(&state_pkt(10.0, true, false, None, None), 50.0, false, 10.2);
        assert!(actions.is_empty());
        assert!(engine.has_pending_client_ignore());
        assert_eq!(reply.ignoring_on_the_fly.as_ref().unwrap().client, Some(1));

        // Matching client ack arrives -> clears suppression
        let (actions, reply) = engine.on_server_state(
            &state_pkt(50.0, false, false, Some(1), None),
            50.0,
            false,
            10.4,
        );
        assert!(actions.is_empty());
        assert!(!engine.has_pending_client_ignore());
        assert!(reply.ignoring_on_the_fly.is_none());

        // Another local change, superseded by server forced override (server = 7)
        let _ = engine.on_local_change(80.0, false, true, 11.0);
        assert!(engine.has_pending_client_ignore());
        let (actions, reply) = engine.on_server_state(
            &state_pkt(42.0, true, true, None, Some(7)),
            80.0,
            false,
            11.2,
        );
        assert!(!engine.has_pending_client_ignore());
        assert_eq!(
            actions,
            vec![SyncAction::SetPaused(true), SyncAction::HardSeek(42.0)]
        );
        assert_eq!(reply.ignoring_on_the_fly.as_ref().unwrap().server, Some(7));
    }

    #[test]
    fn reset_on_connect_clears_inflight_tokens_and_snaps_initial_position() {
        let mut engine = SyncEngine::new(SyncConfig::default());

        // Simulate stale pre-connect local change and slowdown.
        let _ = engine.on_local_change(0.0, true, false, 1.0);
        assert_eq!(engine.client_ignore_seq, 1);

        engine.reset_on_connect();
        assert_eq!(engine.client_ignore_seq, 0);
        assert_eq!(engine.pending_server_ack_seq, None);
        assert!(!engine.is_slowed_down());

        // First server packet after connect (only 2.5s offset, below fastforward_threshold=5.0,
        // no doSeek, no server ignore token) snaps immediately to server position.
        let (actions, reply) = engine.on_server_state(
            &state_pkt(600.0, false, false, None, None),
            597.5,
            true,
            2.0,
        );
        assert_eq!(
            actions,
            vec![SyncAction::SetPaused(false), SyncAction::HardSeek(600.0)]
        );
        let ps = reply.playstate.expect("expected reply playstate");
        assert_eq!(ps.position, Some(600.0));
        assert_eq!(ps.paused, Some(false));
        assert!(reply.ignoring_on_the_fly.is_none());
    }
}
