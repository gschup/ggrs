use std::collections::{vec_deque::Drain, BTreeMap, VecDeque};

use crate::{
    frame_info::PlayerInput,
    network::{
        messages::ConnectionStatus,
        protocol::{Event, UdpProtocol},
    },
    sessions::builder::MAX_EVENT_QUEUE_SIZE,
    Config, Frame, GgrsError, GgrsEvent, GgrsRequest, InputStatus, NetworkStats, NonBlockingSocket,
    SessionState, NULL_FRAME,
};
use tracing::warn;

// The amount of frames the spectator advances in a normal step.
const NORMAL_SPEED: usize = 1;

/// Connects to a remote host in a peer-to-peer fashion without contributing input.
///
/// The host will broadcast all confirmed inputs to this session, allowing it to
/// replay the game as a spectator.
pub struct SpectatorSession<T>
where
    T: Config,
{
    state: SessionState,
    num_players: usize,
    /// BTreeMap so it can grow and shrink as input confirmed get consumed
    inputs: BTreeMap<Frame, Vec<PlayerInput<T::Input>>>,
    host_connect_status: Vec<ConnectionStatus>,
    socket: Box<dyn NonBlockingSocket<T::Address>>,
    host: UdpProtocol<T>,
    event_queue: VecDeque<GgrsEvent<T>>,
    current_frame: Frame,
    last_recv_frame: Frame,
    max_frames_behind: usize,
    catchup_speed: usize,
}

impl<T: Config> SpectatorSession<T> {
    /// Creates a new [`SpectatorSession`] for a spectator.
    /// The session will receive inputs from all players from the given host directly.
    /// The session will use the provided socket.
    pub(crate) fn new(
        num_players: usize,
        socket: Box<dyn NonBlockingSocket<T::Address>>,
        host: UdpProtocol<T>,
        max_frames_behind: usize,
        catchup_speed: usize,
    ) -> Self {
        // host connection status
        let mut host_connect_status = Vec::new();
        for _ in 0..num_players {
            host_connect_status.push(ConnectionStatus::default());
        }

        Self {
            state: SessionState::Synchronizing,
            num_players,
            inputs: BTreeMap::new(),
            host_connect_status,
            socket,
            host,
            event_queue: VecDeque::new(),
            current_frame: NULL_FRAME,
            last_recv_frame: NULL_FRAME,
            max_frames_behind,
            catchup_speed,
        }
    }

    /// Returns the current [`SessionState`] of a session.
    pub fn current_state(&self) -> SessionState {
        self.state
    }

    /// Returns how many confirmed frames the spectator has yet to process.
    ///
    /// Both `last_recv_frame` and `current_frame` are initialised to `NULL_FRAME` (-1),
    /// so this returns `0` before any input has arrived from the host, which is correct:
    /// neither side has advanced yet.  Once the session is running, the invariant
    /// `last_recv_frame >= current_frame` is maintained by the session. Saturation keeps
    /// the accessor panic-free if a custom socket or future change violates it.
    pub fn frames_behind_host(&self) -> usize {
        self.last_recv_frame.saturating_sub(self.current_frame) as usize
    }

    /// Used to fetch some statistics about the quality of the network connection.
    /// # Errors
    /// - Returns [`NotSynchronized`] if the endpoint has not yet started connecting.
    /// - Returns [`NotEnoughData`] if less than one second has elapsed since the connection was
    ///   established. The session may already be [`Running`]; retry after a short delay.
    ///
    /// [`NotSynchronized`]: GgrsError::NotSynchronized
    /// [`NotEnoughData`]: GgrsError::NotEnoughData
    /// [`Running`]: crate::SessionState::Running
    pub fn network_stats(&self) -> Result<NetworkStats, GgrsError> {
        self.host.network_stats()
    }

    /// Returns all events that happened since last queried for events. If the number of stored events exceeds `MAX_EVENT_QUEUE_SIZE`, the oldest events will be discarded.
    pub fn events(&mut self) -> Drain<'_, GgrsEvent<T>> {
        self.event_queue.drain(..)
    }

    /// You should call this to notify GGRS that you are ready to advance your gamestate by a single frame.
    /// Returns an order-sensitive [`Vec<GgrsRequest>`]. You should fulfill all requests in the exact order they are provided.
    /// Failure to do so will cause panics later.
    /// # Errors
    /// - Returns [`NotSynchronized`] if the session is not yet ready to accept input.
    ///   In this case, you either need to start the session or wait for synchronization between clients.
    ///
    /// [`Vec<GgrsRequest>`]: GgrsRequest
    /// [`NotSynchronized`]: GgrsError::NotSynchronized
    pub fn advance_frame(&mut self) -> Result<Vec<GgrsRequest<T>>, GgrsError> {
        // receive info from host, trigger events and send messages
        self.poll_remote_clients();

        if self.state != SessionState::Running {
            return Err(GgrsError::NotSynchronized);
        }

        let mut requests = Vec::new();

        let frames_behind = self.frames_behind_host();
        let frames_to_advance = if frames_behind > self.max_frames_behind {
            self.catchup_speed.min(frames_behind)
        } else {
            NORMAL_SPEED
        };

        for _ in 0..frames_to_advance {
            // get inputs for the next frame
            let frame_to_grab =
                self.current_frame
                    .checked_add(1)
                    .ok_or_else(|| GgrsError::InvalidRequest {
                        info: "Spectator reached the maximum frame number.".to_owned(),
                    })?;
            let synced_inputs = self.inputs_at_frame(frame_to_grab)?;

            requests.push(GgrsRequest::AdvanceFrame {
                inputs: synced_inputs,
            });

            // advance the frame, but only if grabbing the inputs succeeded
            self.current_frame += 1;
        }

        Ok(requests)
    }

    /// Receive UDP packages, distribute them to corresponding UDP endpoints, handle all occurring events and send all outgoing UDP packages.
    /// Should be called periodically by your application to give GGRS a chance to do internal work like packet transmissions.
    pub fn poll_remote_clients(&mut self) {
        // Get all udp packets and distribute them to associated endpoints.
        // The endpoints will handle their packets, which will trigger both events and UPD replies.
        for (from, msg) in &self.socket.receive_all_messages() {
            if self.host.is_handling_message(from) {
                self.host.handle_message(msg);
            }
        }

        // run host poll and get events. This will trigger additional UDP packets to be sent.
        let mut events = VecDeque::new();
        let addr = self.host.peer_addr();
        for event in self.host.poll(&self.host_connect_status) {
            events.push_back((event, addr.clone()));
        }

        // handle all events locally
        for (event, addr) in events {
            self.handle_event(event, addr);
        }

        // send out all pending UDP messages
        self.host.send_all_messages(&mut self.socket);
    }

    /// Sets the catch-up speed at runtime (see [`SessionBuilder::with_catchup_speed`])
    ///
    /// A value above 1 makes [`advance_frame`] return multiple [`AdvanceFrame`] requests per call, all fulfilled within the same tick of your game loop.
    /// Use wisely because depending on your engine/stack, it might make your simulation drift.
    ///
    /// # Errors
    /// - Returns [`InvalidRequest`] if `catchup_speed` is 0.
    ///
    /// [`advance_frame`]: Self::advance_frame
    /// [`AdvanceFrame`]: crate::GgrsRequest::AdvanceFrame
    ///
    /// [`InvalidRequest`]: GgrsError::InvalidRequest
    /// [`SessionBuilder::with_catchup_speed`]: crate::SessionBuilder::with_catchup_speed
    pub fn set_catchup_speed(&mut self, catchup_speed: usize) -> Result<(), GgrsError> {
        if catchup_speed < 1 {
            return Err(GgrsError::InvalidRequest {
                info: "Catchup speed cannot be smaller than 1.".to_owned(),
            });
        }

        self.catchup_speed = catchup_speed;
        Ok(())
    }

    /// Returns the current frame of a session.
    pub fn current_frame(&self) -> Frame {
        self.current_frame
    }

    /// Returns the number of players this session was constructed with.
    pub fn num_players(&self) -> usize {
        self.num_players
    }

    fn inputs_at_frame(
        &mut self,
        frame_to_grab: Frame,
    ) -> Result<Vec<(T::Input, InputStatus)>, GgrsError> {
        // We haven't received the input from the host yet. Wait.
        let Some(player_inputs) = self.inputs.remove(&frame_to_grab) else {
            return Err(GgrsError::PredictionThreshold);
        };

        Ok(player_inputs
            .iter()
            .enumerate()
            .map(|(handle, player_input)| {
                if self.host_connect_status[handle].disconnected
                    && self.host_connect_status[handle].last_frame < frame_to_grab
                {
                    (player_input.input, InputStatus::Disconnected)
                } else {
                    (player_input.input, InputStatus::Confirmed)
                }
            })
            .collect())
    }

    fn handle_event(&mut self, event: Event<T>, addr: T::Address) {
        match event {
            // forward to user
            Event::Synchronizing { total, count } => {
                self.event_queue
                    .push_back(GgrsEvent::Synchronizing { addr, total, count });
            }
            // forward to user
            Event::NetworkInterrupted { disconnect_timeout } => {
                self.event_queue.push_back(GgrsEvent::NetworkInterrupted {
                    addr,
                    disconnect_timeout,
                });
            }
            // forward to user
            Event::NetworkResumed => {
                self.event_queue
                    .push_back(GgrsEvent::NetworkResumed { addr });
            }
            // synced with the host, then forward to user
            Event::Synchronized => {
                self.state = SessionState::Running;
                self.event_queue.push_back(GgrsEvent::Synchronized { addr });
            }
            // disconnect the player, then forward to user
            Event::Disconnected => {
                self.event_queue.push_back(GgrsEvent::Disconnected { addr });
            }
            // add the input and all associated information
            Event::Input { input, player } => {
                if player >= self.num_players {
                    warn!(
                        "Ignoring spectator input for invalid player index {player} (num_players {})",
                        self.num_players
                    );
                    return;
                }
                if input.frame < self.last_recv_frame {
                    warn!(
                        "Ignoring out-of-order spectator input for frame {} (last received {})",
                        input.frame, self.last_recv_frame
                    );
                    return;
                }
                // save the input
                let num_players = self.num_players;
                let row = self
                    .inputs
                    .entry(input.frame)
                    .or_insert_with(|| vec![PlayerInput::blank_input(NULL_FRAME); num_players]);
                row[player] = input;
                self.last_recv_frame = input.frame;

                // update the frame advantage
                self.host.update_local_frame_advantage(input.frame);

                // update the host connection status
                for i in 0..self.num_players {
                    self.host_connect_status[i] = self.host.peer_connect_status(i);
                }
            }
        }

        // check event queue size and discard oldest events if too big
        while self.event_queue.len() > MAX_EVENT_QUEUE_SIZE {
            self.event_queue.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::messages::Message;
    use crate::network::protocol::UdpProtocol;
    use crate::{DesyncDetection, PredictRepeatLast};
    use instant::Duration;
    use std::net::SocketAddr;

    struct NoopSocket;

    impl NonBlockingSocket<SocketAddr> for NoopSocket {
        fn send_to(&mut self, _msg: &Message, _addr: &SocketAddr) {}
        fn receive_all_messages(&mut self) -> Vec<(SocketAddr, Message)> {
            Vec::new()
        }
    }

    struct TestConfig;

    impl Config for TestConfig {
        type Input = u8;
        type InputPredictor = PredictRepeatLast;
        type State = ();
        type Address = SocketAddr;
    }

    fn session() -> SpectatorSession<TestConfig> {
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let host = UdpProtocol::new(
            vec![0],
            addr,
            1,
            1,
            Duration::from_millis(2000),
            Duration::from_millis(500),
            60,
            DesyncDetection::Off,
        );
        SpectatorSession::new(1, Box::new(NoopSocket), host, 10, 1)
    }

    #[test]
    fn spectator_advance_at_frame_limit_errors_without_overflow() {
        let mut session = session();
        session.state = SessionState::Running;
        session.current_frame = Frame::MAX;
        session.last_recv_frame = Frame::MAX;
        assert!(matches!(
            session.advance_frame(),
            Err(GgrsError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn spectator_input_ingestion_rejects_invalid_players_and_stale_frames() {
        let mut session = session();
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        session.handle_event(
            Event::Input {
                input: PlayerInput::new(0, 0u8),
                player: 1,
            },
            addr,
        );
        assert!(session.inputs.is_empty());

        session.handle_event(
            Event::Input {
                input: PlayerInput::new(2, 1u8),
                player: 0,
            },
            addr,
        );
        assert!(session.inputs.contains_key(&2));

        session.handle_event(
            Event::Input {
                input: PlayerInput::new(1, 2u8),
                player: 0,
            },
            addr,
        );
        assert!(!session.inputs.contains_key(&1));
        assert_eq!(session.inputs.len(), 1);
    }
}
