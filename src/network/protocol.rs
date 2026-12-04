use bincode::Options as _;

use crate::frame_info::PlayerInput;
use crate::network::compression::{decode, encode};
use crate::network::messages::{
    ChecksumReport, ConnectionStatus, Input, InputAck, Message, MessageBody, MessageHeader,
    QualityReply, QualityReport, SyncReply, SyncRequest,
};
use crate::time_sync::TimeSync;
use crate::{
    Config, DesyncDetection, Frame, GgrsError, NonBlockingSocket, PlayerHandle, NULL_FRAME,
};
use tracing::{trace, warn};

use instant::{Duration, Instant};
use std::collections::vec_deque::Drain;
use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::TryFrom;
use std::ops::Add;

use super::network_stats::NetworkStats;

const NUM_SYNC_PACKETS: u32 = 5;
const UDP_SHUTDOWN_TIMER: u64 = 5000;
const PENDING_OUTPUT_SIZE: usize = 128;
/// How often to re-send handshake packets while waiting for the remote to respond.
/// Only active during the synchronization phase (typically < 1 second).
const SYNC_RETRY_INTERVAL: Duration = Duration::from_millis(200);
/// How often to re-send input packets that have not yet been acknowledged by the remote.
/// At 60 FPS inputs are already sent every ~16ms; this is the explicit retry floor for
/// cases where a packet is dropped and no subsequent frame sends cover it in time.
const RUNNING_RETRY_INTERVAL: Duration = Duration::from_millis(200);
/// How often to send a keepalive packet when there is no other outgoing traffic.
/// Prevents the remote's disconnect timer from firing during pauses or low-input periods.
/// Must be well below `disconnect_timeout` (default 2 s).
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_millis(200);
/// How often to send a quality/ping report to the remote.
/// Drives the rolling RTT and frame-advantage estimates exposed by `network_stats()`;
/// at 200 ms this gives ~5 stat updates per second.
const QUALITY_REPORT_INTERVAL: Duration = Duration::from_millis(200);
/// Number of old checksums to keep in memory
pub const MAX_CHECKSUM_HISTORY_SIZE: usize = 32;

fn millis_since_epoch() -> u128 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            // A clock set before the Unix epoch must not crash the network loop;
            // a zero timestamp simply makes the peer's RTT sample stale.
            .unwrap_or_default()
            .as_millis()
    }
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::new_0().get_time() as u128
    }
}

// byte-encoded data representing the inputs of a client, possibly for multiple players at the same time
#[derive(Clone)]
pub(crate) struct InputBytes {
    /// The frame to which this info belongs to. -1/[`NULL_FRAME`] represents an invalid frame
    pub frame: Frame,
    /// An input buffer that will hold input data
    pub bytes: Vec<u8>,
}

impl InputBytes {
    fn zeroed<T: Config>(num_players: usize) -> Self {
        let input_size =
            bincode::serialized_size(&T::Input::default()).expect("input serialization failed");
        let size = (input_size as usize) * num_players;
        Self {
            frame: NULL_FRAME,
            bytes: vec![0; size],
        }
    }

    pub(crate) fn from_inputs<T: Config>(
        num_players: usize,
        inputs: &HashMap<PlayerHandle, PlayerInput<T::Input>>,
    ) -> Self {
        let mut bytes = Vec::new();
        let mut frame = NULL_FRAME;
        // in ascending order
        for handle in 0..num_players {
            if let Some(input) = inputs.get(&handle) {
                assert!(frame == NULL_FRAME || input.frame == NULL_FRAME || frame == input.frame);
                if input.frame != NULL_FRAME {
                    frame = input.frame;
                }

                bincode::serialize_into(&mut bytes, &input.input)
                    .expect("input serialization failed");
            }
        }
        Self { frame, bytes }
    }

    fn to_player_inputs<T: Config>(
        &self,
        num_players: usize,
    ) -> Result<Vec<PlayerInput<T::Input>>, String> {
        if num_players == 0 {
            return Err("packet has no player inputs to decode".to_owned());
        }
        if !self.bytes.len().is_multiple_of(num_players) {
            return Err(format!(
                "input byte length {} is not divisible by player count {num_players}",
                self.bytes.len()
            ));
        }

        let mut player_inputs = Vec::new();
        let size = self.bytes.len() / num_players;
        for p in 0..num_players {
            let start = p * size;
            let end = start + size;
            let player_byte_slice = &self.bytes[start..end];
            // Preserve bincode's fixed-int wire format and trailing-byte
            // behaviour, but bound decoding to the per-player slice so a
            // hostile length prefix cannot force a large allocation inside a
            // custom Input deserializer.
            let decoder = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .with_limit(player_byte_slice.len() as u64)
                .allow_trailing_bytes();
            let input: T::Input = decoder
                .deserialize(player_byte_slice)
                .map_err(|e| format!("failed to deserialize input for player {p}: {e}"))?;
            player_inputs.push(PlayerInput::new(self.frame, input));
        }
        Ok(player_inputs)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Event<T>
where
    T: Config,
{
    /// The session is currently synchronizing with the remote client. It will continue until `count` reaches `total`.
    Synchronizing { total: u32, count: u32 },
    /// The session is now synchronized with the remote client.
    Synchronized,
    /// The session has received an input from the remote client. This event will not be forwarded to the user.
    Input {
        input: PlayerInput<T::Input>,
        player: PlayerHandle,
    },
    /// The remote client has disconnected.
    Disconnected,
    /// The session has not received packets from the remote client since `disconnect_timeout` ms.
    NetworkInterrupted { disconnect_timeout: u128 },
    /// Sent only after a `NetworkInterrupted` event, if communication has resumed.
    NetworkResumed,
}

#[derive(Debug, PartialEq, Eq)]
enum ProtocolState {
    Initializing,
    Synchronizing,
    Running,
    Disconnected,
    Shutdown,
}

pub(crate) struct UdpProtocol<T>
where
    T: Config,
{
    num_players: usize,
    handles: Vec<PlayerHandle>,
    send_queue: VecDeque<Message>,
    event_queue: VecDeque<Event<T>>,

    // state
    state: ProtocolState,
    sync_remaining_roundtrips: u32,
    sync_random_requests: HashSet<u32>,
    running_last_quality_report: Instant,
    running_last_input_recv: Instant,
    disconnect_notify_sent: bool,
    disconnect_event_sent: bool,

    // constants
    disconnect_timeout: Duration,
    disconnect_notify_start: Duration,
    shutdown_timeout: Instant,
    fps: usize,
    magic: u16,

    // the other client
    peer_addr: T::Address,
    remote_magic: u16,
    peer_connect_status: Vec<ConnectionStatus>,

    // input compression
    pending_output: VecDeque<InputBytes>,
    last_acked_input: InputBytes,
    recv_inputs: HashMap<Frame, InputBytes>,
    /// The highest frame in `recv_inputs`, tracked so we don't scan the map for it.
    last_recv_frame: Frame,

    // time sync
    time_sync_layer: TimeSync,
    local_frame_advantage: i32,
    remote_frame_advantage: i32,

    // network
    stats_start_time: u128,
    round_trip_time: u128,
    last_send_time: Instant,
    last_sync_request_time: Instant,
    last_recv_time: Instant,

    // debug desync
    pub(crate) pending_checksums: HashMap<Frame, u128>,
    desync_detection: DesyncDetection,
}

impl<T: Config> PartialEq for UdpProtocol<T> {
    fn eq(&self, other: &Self) -> bool {
        self.peer_addr == other.peer_addr
    }
}

impl<T: Config> UdpProtocol<T> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        mut handles: Vec<PlayerHandle>,
        peer_addr: T::Address,
        num_players: usize,
        local_players: usize,
        disconnect_timeout: Duration,
        disconnect_notify_start: Duration,
        fps: usize,
        desync_detection: DesyncDetection,
    ) -> Self {
        let mut magic = rand::random::<u16>();
        while magic == 0 {
            magic = rand::random::<u16>();
        }

        handles.sort_unstable();
        let recv_player_num = handles.len();

        // peer connection status
        let mut peer_connect_status = Vec::new();
        for _ in 0..num_players {
            peer_connect_status.push(ConnectionStatus::default());
        }

        // received input history
        let mut recv_inputs = HashMap::new();
        recv_inputs.insert(NULL_FRAME, InputBytes::zeroed::<T>(recv_player_num));

        Self {
            num_players,
            handles,
            send_queue: VecDeque::new(),
            event_queue: VecDeque::new(),

            // state
            state: ProtocolState::Initializing,
            sync_remaining_roundtrips: NUM_SYNC_PACKETS,
            sync_random_requests: HashSet::new(),
            running_last_quality_report: Instant::now(),
            running_last_input_recv: Instant::now(),
            disconnect_notify_sent: false,
            disconnect_event_sent: false,

            // constants
            disconnect_timeout,
            disconnect_notify_start,
            shutdown_timeout: Instant::now(),
            fps,
            magic,

            // the other client
            peer_addr,
            remote_magic: 0,
            peer_connect_status,

            // input compression
            pending_output: VecDeque::with_capacity(PENDING_OUTPUT_SIZE),
            last_acked_input: InputBytes::zeroed::<T>(local_players),
            recv_inputs,
            last_recv_frame: NULL_FRAME,

            // time sync
            time_sync_layer: TimeSync::new(),
            local_frame_advantage: 0,
            remote_frame_advantage: 0,

            // network
            stats_start_time: 0,
            round_trip_time: 0,
            last_send_time: Instant::now(),
            last_sync_request_time: Instant::now(),
            last_recv_time: Instant::now(),

            // debug desync
            pending_checksums: HashMap::new(),
            desync_detection,
        }
    }

    pub(crate) fn update_local_frame_advantage(&mut self, local_frame: Frame) {
        if local_frame == NULL_FRAME || self.last_recv_frame == NULL_FRAME {
            return;
        }
        // Estimate which frame the other client is on by looking at the last frame they gave us plus some delta for the packet roundtrip time.
        // RTT and FPS are both peer/config controlled. Use saturating
        // arithmetic so an absurd pong value or FPS cannot overflow the
        // frame-advantage estimate.
        let ping = i32::try_from(self.round_trip_time / 2).unwrap_or(i32::MAX);
        let fps = i32::try_from(self.fps).unwrap_or(i32::MAX);
        let ping_frames = ping.saturating_mul(fps) / 1000;
        let remote_frame = self.last_recv_frame.saturating_add(ping_frames);
        // Our frame "advantage" is how many frames behind the remote client we are. (It's an advantage because they will have to predict more often)
        self.local_frame_advantage = remote_frame.saturating_sub(local_frame);
    }

    pub(crate) fn network_stats(&self) -> Result<NetworkStats, GgrsError> {
        if self.state != ProtocolState::Synchronizing && self.state != ProtocolState::Running {
            return Err(GgrsError::NotSynchronized);
        }

        let now = millis_since_epoch();
        let seconds = now.saturating_sub(self.stats_start_time) / 1000;
        if seconds == 0 {
            return Err(GgrsError::NotEnoughData);
        }

        Ok(NetworkStats {
            ping: self.round_trip_time,
            send_queue_len: self.pending_output.len(),
            local_frames_behind: self.local_frame_advantage,
            remote_frames_behind: self.remote_frame_advantage,
        })
    }

    pub(crate) fn handles(&self) -> &Vec<PlayerHandle> {
        &self.handles
    }

    pub(crate) fn pending_output_len(&self) -> usize {
        self.pending_output.len()
    }

    pub(crate) fn is_synchronized(&self) -> bool {
        self.state == ProtocolState::Running
            || self.state == ProtocolState::Disconnected
            || self.state == ProtocolState::Shutdown
    }

    pub(crate) fn is_running(&self) -> bool {
        self.state == ProtocolState::Running
    }

    pub(crate) fn is_handling_message(&self, addr: &T::Address) -> bool {
        self.peer_addr == *addr
    }

    pub(crate) fn peer_connect_status(&self, handle: PlayerHandle) -> ConnectionStatus {
        self.peer_connect_status[handle]
    }

    pub(crate) fn disconnect(&mut self) {
        if self.state == ProtocolState::Shutdown {
            return;
        }

        self.state = ProtocolState::Disconnected;
        // schedule the timeout which will lead to shutdown
        self.shutdown_timeout = Instant::now().add(Duration::from_millis(UDP_SHUTDOWN_TIMER));
    }

    pub(crate) fn synchronize(&mut self) {
        assert_eq!(self.state, ProtocolState::Initializing);
        self.state = ProtocolState::Synchronizing;
        self.sync_remaining_roundtrips = NUM_SYNC_PACKETS;
        self.stats_start_time = millis_since_epoch();
        self.send_sync_request();
    }

    pub(crate) fn average_frame_advantage(&self) -> i32 {
        self.time_sync_layer.average_frame_advantage()
    }

    pub(crate) fn peer_addr(&self) -> T::Address {
        self.peer_addr.clone()
    }

    pub(crate) fn poll(&mut self, connect_status: &[ConnectionStatus]) -> Drain<'_, Event<T>> {
        let now = Instant::now();
        match self.state {
            ProtocolState::Synchronizing => {
                // some time has passed, let us send another sync request
                if self.last_sync_request_time + SYNC_RETRY_INTERVAL < now {
                    self.send_sync_request();
                }
            }
            ProtocolState::Running => {
                // resend pending inputs, if some time has passed without sending or receiving inputs
                if self.running_last_input_recv + RUNNING_RETRY_INTERVAL < now {
                    self.send_pending_output(connect_status);
                    self.running_last_input_recv = Instant::now();
                }

                // periodically send a quality report
                if self.running_last_quality_report + QUALITY_REPORT_INTERVAL < now {
                    self.send_quality_report();
                }

                // send keep alive packet if we didn't send a packet for some time
                if self.last_send_time + KEEP_ALIVE_INTERVAL < now {
                    self.send_keep_alive();
                }

                // trigger a NetworkInterrupted event if we didn't receive a packet for some time
                if !self.disconnect_notify_sent
                    && self.last_recv_time + self.disconnect_notify_start < now
                {
                    let duration: Duration = self
                        .disconnect_timeout
                        .saturating_sub(self.disconnect_notify_start);
                    self.event_queue.push_back(Event::NetworkInterrupted {
                        disconnect_timeout: Duration::as_millis(&duration),
                    });
                    self.disconnect_notify_sent = true;
                }

                // if we pass the disconnect_timeout threshold, send an event to disconnect
                if !self.disconnect_event_sent
                    && self.last_recv_time + self.disconnect_timeout < now
                {
                    self.event_queue.push_back(Event::Disconnected);
                    self.disconnect_event_sent = true;
                }
            }
            ProtocolState::Disconnected => {
                if self.shutdown_timeout < Instant::now() {
                    self.state = ProtocolState::Shutdown;
                }
            }
            ProtocolState::Initializing | ProtocolState::Shutdown => (),
        }
        self.event_queue.drain(..)
    }

    fn pop_pending_output(&mut self, ack_frame: Frame) {
        while !self.pending_output.is_empty() {
            if let Some(input) = self.pending_output.front() {
                if input.frame <= ack_frame {
                    self.last_acked_input = self
                        .pending_output
                        .pop_front()
                        .expect("Expected input to exist");
                } else {
                    break;
                }
            }
        }
    }

    /*
     *  SENDING MESSAGES
     */

    pub(crate) fn send_all_messages(
        &mut self,
        socket: &mut Box<dyn NonBlockingSocket<T::Address>>,
    ) {
        if self.state == ProtocolState::Shutdown {
            trace!(
                "Protocol is shutting down; dropping {} messages",
                self.send_queue.len()
            );
            self.send_queue.drain(..);
            return;
        }

        if self.send_queue.is_empty() {
            // avoid log spam if there's nothing to send
            return;
        }

        let num_messages = self.send_queue.len();
        trace!("Sending {num_messages} messages over socket");
        for msg in self.send_queue.drain(..) {
            socket.send_to(&msg, &self.peer_addr);
        }
    }

    pub(crate) fn send_input(
        &mut self,
        inputs: &HashMap<PlayerHandle, PlayerInput<T::Input>>,
        connect_status: &[ConnectionStatus],
    ) {
        if self.state != ProtocolState::Running {
            return;
        }

        let endpoint_data = InputBytes::from_inputs::<T>(self.num_players, inputs);
        self.send_input_bytes(endpoint_data, connect_status);
    }

    pub(crate) fn send_input_bytes(
        &mut self,
        endpoint_data: InputBytes,
        connect_status: &[ConnectionStatus],
    ) {
        if self.state != ProtocolState::Running {
            return;
        }

        // register the input and advantages in the time sync layer
        self.time_sync_layer.advance_frame(
            endpoint_data.frame,
            self.local_frame_advantage,
            self.remote_frame_advantage,
        );

        self.pending_output.push_back(endpoint_data);

        // we should never have so much pending input for a remote player (if they didn't ack, we should stop at MAX_PREDICTION_THRESHOLD)
        // this is a spectator that didn't ack our input, we just disconnect them
        if self.pending_output.len() > PENDING_OUTPUT_SIZE {
            self.event_queue.push_back(Event::Disconnected);
        }

        self.send_pending_output(connect_status);
    }

    fn send_pending_output(&mut self, connect_status: &[ConnectionStatus]) {
        let mut body = Input::default();

        if let Some(input) = self.pending_output.front() {
            assert!(
                self.last_acked_input.frame == NULL_FRAME
                    || self.last_acked_input.frame.saturating_add(1) == input.frame
            );
            body.start_frame = input.frame;
            body.base_frame = self.last_acked_input.frame;

            // encode all pending inputs to a byte buffer
            body.bytes = encode(
                &self.last_acked_input.bytes,
                self.pending_output.iter().map(|gi| &gi.bytes),
            );
            trace!(
                "Encoded {} bytes from {} pending output(s) into {} bytes",
                {
                    let mut sum = 0;
                    for gi in &self.pending_output {
                        sum += gi.bytes.len();
                    }
                    sum
                },
                self.pending_output.len(),
                body.bytes.len()
            );

            body.ack_frame = self.last_recv_frame;
            body.disconnect_requested = self.state == ProtocolState::Disconnected;
            connect_status.clone_into(&mut body.peer_connect_status);

            self.queue_message(MessageBody::Input(body));
        }
    }

    fn send_input_ack(&mut self) {
        let body = InputAck {
            ack_frame: self.last_recv_frame,
        };

        self.queue_message(MessageBody::InputAck(body));
    }

    fn send_keep_alive(&mut self) {
        self.queue_message(MessageBody::KeepAlive);
    }

    fn send_sync_request(&mut self) {
        self.last_sync_request_time = Instant::now();
        let random_number = rand::random::<u32>();
        self.sync_random_requests.insert(random_number);
        let body = SyncRequest {
            random_request: random_number,
        };
        self.queue_message(MessageBody::SyncRequest(body));
    }

    fn send_quality_report(&mut self) {
        self.running_last_quality_report = Instant::now();
        let body = QualityReport {
            frame_advantage: i16::try_from(
                self.local_frame_advantage
                    .clamp(i32::from(i16::MIN), i32::from(i16::MAX)),
            )
            .expect("local_frame_advantage should have been clamped into the range of an i16"),
            ping: millis_since_epoch(),
        };

        self.queue_message(MessageBody::QualityReport(body));
    }

    fn queue_message(&mut self, body: MessageBody) {
        trace!("Queuing message to {:?}: {:?}", self.peer_addr, body);

        // set the header
        let header = MessageHeader { magic: self.magic };
        let msg = Message { header, body };

        self.last_send_time = Instant::now();

        // add the packet to the back of the send queue
        self.send_queue.push_back(msg);
    }

    /*
     *  RECEIVING MESSAGES
     */

    pub(crate) fn handle_message(&mut self, msg: &Message) {
        trace!("Handling message from {:?}: {:?}", self.peer_addr, msg);

        // don't handle messages if shutdown
        if self.state == ProtocolState::Shutdown {
            trace!("Protocol is shutting down; ignoring message");
            return;
        }

        // filter packets that don't match the magic if we have set it already
        if self.remote_magic != 0 && msg.header.magic != self.remote_magic {
            trace!("Received message with wrong magic; ignoring");
            return;
        }

        // update time when we last received packages
        self.last_recv_time = Instant::now();

        // if the connection has been marked as interrupted, send an event to signal we are receiving again
        if self.disconnect_notify_sent && self.state == ProtocolState::Running {
            trace!("Received message on interrupted protocol; sending NetworkResumed event");
            self.disconnect_notify_sent = false;
            self.event_queue.push_back(Event::NetworkResumed);
        }

        // handle the message
        match &msg.body {
            MessageBody::SyncRequest(body) => self.on_sync_request(*body),
            MessageBody::SyncReply(body) => self.on_sync_reply(msg.header, *body),
            MessageBody::Input(body) => self.on_input(body),
            MessageBody::InputAck(body) => self.on_input_ack(*body),
            MessageBody::QualityReport(body) => self.on_quality_report(body),
            MessageBody::QualityReply(body) => self.on_quality_reply(body),
            MessageBody::ChecksumReport(body) => self.on_checksum_report(body),
            MessageBody::KeepAlive => (),
        }
    }

    /// Upon receiving a `SyncRequest`, answer with a `SyncReply` with the proper data
    fn on_sync_request(&mut self, body: SyncRequest) {
        let reply_body = SyncReply {
            random_reply: body.random_request,
        };
        self.queue_message(MessageBody::SyncReply(reply_body));
    }

    /// Upon receiving a `SyncReply`, check validity and either continue the synchronization process or conclude synchronization.
    fn on_sync_reply(&mut self, header: MessageHeader, body: SyncReply) {
        // ignore sync replies when not syncing
        if self.state != ProtocolState::Synchronizing {
            return;
        }
        // this is not the correct reply
        if !self.sync_random_requests.remove(&body.random_reply) {
            return;
        }
        // the sync reply is good, so we send a sync request again until we have finished the required roundtrips. Then, we can conclude the syncing process.
        self.sync_remaining_roundtrips -= 1;
        if self.sync_remaining_roundtrips > 0 {
            // register an event
            let evt = Event::Synchronizing {
                total: NUM_SYNC_PACKETS,
                count: NUM_SYNC_PACKETS - self.sync_remaining_roundtrips,
            };
            self.event_queue.push_back(evt);
            // send another sync request
            self.send_sync_request();
        } else {
            // switch to running state
            self.state = ProtocolState::Running;
            // register an event
            self.event_queue.push_back(Event::Synchronized);
            // the remote endpoint is now "authorized"
            self.remote_magic = header.magic;
        }
    }

    fn on_input(&mut self, body: &Input) {
        if !body.disconnect_requested && body.peer_connect_status.len() != self.num_players {
            warn!(
                "Discarding input packet with {} connection statuses; expected {}",
                body.peer_connect_status.len(),
                self.num_players
            );
            return;
        }

        if body.start_frame < 0 {
            warn!(
                "Discarding input packet with invalid start frame {}",
                body.start_frame
            );
            return;
        }

        // A legitimate peer only has PENDING_OUTPUT_SIZE unacknowledged frames
        // in flight. Reject absurd jumps so a hostile peer cannot push the
        // session's frame counters far into the future.
        let max_start_frame = if self.last_recv_frame == NULL_FRAME {
            PENDING_OUTPUT_SIZE as Frame
        } else {
            self.last_recv_frame
                .saturating_add(PENDING_OUTPUT_SIZE as Frame)
        };
        if body.start_frame > max_start_frame {
            warn!(
                "Discarding input packet starting at frame {} (last received {}, limit {})",
                body.start_frame, self.last_recv_frame, max_start_frame
            );
            return;
        }

        // drop pending outputs until the ack frame
        self.pop_pending_output(body.ack_frame);

        // update the peer connection status
        if body.disconnect_requested {
            // if a disconnect is requested, disconnect now
            if self.state != ProtocolState::Disconnected && !self.disconnect_event_sent {
                self.event_queue.push_back(Event::Disconnected);
                self.disconnect_event_sent = true;
            }
        } else {
            // update the peer connection status
            for i in 0..self.peer_connect_status.len() {
                self.peer_connect_status[i].disconnected = body.peer_connect_status[i].disconnected
                    || self.peer_connect_status[i].disconnected;
                self.peer_connect_status[i].last_frame = std::cmp::max(
                    self.peer_connect_status[i].last_frame,
                    body.peer_connect_status[i].last_frame,
                );
            }
        }

        // the peer encodes against the last input it knows we received, which directly precedes
        // the encoded inputs, or against the blank input if it hasn't heard an ack yet
        if body.base_frame != NULL_FRAME && body.base_frame != body.start_frame - 1 {
            warn!(
                "Discarding input packet starting at frame {} with invalid base frame {}",
                body.start_frame, body.base_frame
            );
            return;
        }
        let decode_frame = body.base_frame;

        // if we have the necessary input saved, we decode
        if let Some(decode_inp) = self.recv_inputs.get(&decode_frame) {
            self.running_last_input_recv = Instant::now();

            let recv_inputs = match decode(&decode_inp.bytes, &body.bytes) {
                Ok(inputs) => inputs,
                Err(e) => {
                    warn!("Failed to decode input packet, discarding: {e}");
                    return;
                }
            };

            // The sender keeps at most PENDING_OUTPUT_SIZE inputs in flight.
            // Reject packets that expand beyond that instead of processing an
            // arbitrarily large decoded stream.
            if recv_inputs.len() > PENDING_OUTPUT_SIZE {
                warn!(
                    "Discarding input packet with {} decoded inputs; limit is {}",
                    recv_inputs.len(),
                    PENDING_OUTPUT_SIZE
                );
                return;
            }

            // Frame numbers are i32. Reject a packet whose decoded input count
            // would overflow past i32::MAX instead of panicking in the loop.
            let last_offset = i32::try_from(recv_inputs.len())
                .unwrap_or(i32::MAX)
                .saturating_sub(1);
            if body.start_frame.checked_add(last_offset).is_none() {
                warn!(
                    "Discarding input packet starting at frame {} with {} decoded inputs: frame overflow",
                    body.start_frame,
                    recv_inputs.len()
                );
                return;
            }

            for (i, inp) in recv_inputs.into_iter().enumerate() {
                let inp_frame = body.start_frame + i as i32;
                // skip inputs that we don't need
                if inp_frame <= self.last_recv_frame {
                    continue;
                }

                let input_data = InputBytes {
                    frame: inp_frame,
                    bytes: inp,
                };
                // send the input to the session
                let player_inputs = match input_data.to_player_inputs::<T>(self.handles.len()) {
                    Ok(inputs) => inputs,
                    Err(e) => {
                        warn!("Discarding input packet for frame {inp_frame}: {e}");
                        return;
                    }
                };
                self.recv_inputs.insert(input_data.frame, input_data);
                self.last_recv_frame = inp_frame;

                for (i, player_input) in player_inputs.into_iter().enumerate() {
                    self.event_queue.push_back(Event::Input {
                        input: player_input,
                        player: self.handles[i],
                    });
                }
            }

            // send an input ack
            self.send_input_ack();

            // the peer only moves its base frame forward, so older inputs are never needed again.
            // A well-behaved peer never has more than PENDING_OUTPUT_SIZE inputs pending, which
            // bounds what we keep even if it never advances its base frame.
            let oldest_kept = std::cmp::max(
                body.base_frame,
                self.last_recv_frame - PENDING_OUTPUT_SIZE as i32,
            );
            self.recv_inputs.retain(|&k, _| k >= oldest_kept);
        } else {
            trace!(
                "Discarding input packet starting at frame {} without decode reference frame {} (last received frame {})",
                body.start_frame,
                decode_frame,
                self.last_recv_frame
            );
        }
    }

    /// Upon receiving a `InputAck`, discard the oldest buffered input including the acked input.
    fn on_input_ack(&mut self, body: InputAck) {
        self.pop_pending_output(body.ack_frame);
    }

    /// Upon receiving a `QualityReport`, update network stats and reply with a `QualityReply`.
    fn on_quality_report(&mut self, body: &QualityReport) {
        self.remote_frame_advantage = i32::from(body.frame_advantage);
        let reply_body = QualityReply { pong: body.ping };
        self.queue_message(MessageBody::QualityReply(reply_body));
    }

    /// Upon receiving a `QualityReply`, update network stats.
    fn on_quality_reply(&mut self, body: &QualityReply) {
        let millis = millis_since_epoch();
        // Use saturating_sub: if the clock went backward (NTP step) or the
        // remote sent a tampered pong value, we get 0ms RTT rather than a panic.
        self.round_trip_time = millis.saturating_sub(body.pong);
    }

    /// Upon receiving a `ChecksumReport`, add it to the checksum history
    fn on_checksum_report(&mut self, body: &ChecksumReport) {
        let DesyncDetection::On { interval } = self.desync_detection else {
            // Mismatched configuration or a stray/hostile packet. Ignoring is
            // safer than a debug-build assertion panic in the network loop.
            warn!("Received checksum report while desync detection is off; ignoring");
            return;
        };

        if body.frame < 0 {
            warn!(
                "Ignoring checksum report for invalid negative frame {}",
                body.frame
            );
            return;
        }

        if self.pending_checksums.len() >= MAX_CHECKSUM_HISTORY_SIZE {
            // Use i64 and saturating arithmetic: `body.frame` is peer-controlled
            // and may be near i32::MIN, and `interval` may be large.
            let window = (MAX_CHECKSUM_HISTORY_SIZE as i64 - 1)
                .saturating_mul(i32::try_from(interval).unwrap_or(i32::MAX) as i64);
            let oldest_frame_to_keep = (body.frame as i64)
                .saturating_sub(window)
                .clamp(i32::MIN as i64, i32::MAX as i64)
                as i32;
            self.pending_checksums
                .retain(|&frame, _| frame >= oldest_frame_to_keep);
        }
        self.pending_checksums.insert(body.frame, body.checksum);
    }

    pub(crate) fn send_checksum_report(&mut self, frame_to_send: Frame, checksum: u128) {
        let body = ChecksumReport {
            frame: frame_to_send,
            checksum,
        };
        self.queue_message(MessageBody::ChecksumReport(body));
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use crate::network::compression::encode;
    use crate::PredictRepeatLast;
    use serde::{Deserialize, Serialize};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[derive(Copy, Clone, PartialEq, Default, Serialize, Deserialize)]
    struct TestInput {
        inp: u8,
    }

    struct TestConfig;

    impl Config for TestConfig {
        type Input = TestInput;
        type InputPredictor = PredictRepeatLast;
        type State = ();
        type Address = SocketAddr;
    }

    /// A Copy input with a deliberately fallible, allocating deserializer, used
    /// to verify that per-player decoding is bounded.
    #[derive(Copy, Clone, PartialEq, Default)]
    struct AllocInput(u8);

    impl Serialize for AllocInput {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            serializer.serialize_u8(self.0)
        }
    }

    impl<'de> Deserialize<'de> for AllocInput {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let bytes = Vec::<u8>::deserialize(deserializer)?;
            Ok(Self(bytes.first().copied().unwrap_or(0)))
        }
    }

    struct AllocConfig;

    impl Config for AllocConfig {
        type Input = AllocInput;
        type InputPredictor = PredictRepeatLast;
        type State = ();
        type Address = SocketAddr;
    }

    fn localhost(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn running_protocol(handles: Vec<PlayerHandle>, num_players: usize) -> UdpProtocol<TestConfig> {
        let mut protocol = UdpProtocol::new(
            handles,
            localhost(9000),
            num_players,
            1,
            Duration::from_millis(2000),
            Duration::from_millis(500),
            60,
            DesyncDetection::Off,
        );
        protocol.state = ProtocolState::Running;
        protocol
    }

    fn input_message(body: Input) -> Message {
        Message {
            header: MessageHeader { magic: 0 },
            body: MessageBody::Input(body),
        }
    }

    fn checksum_message(frame: Frame, checksum: u128) -> Message {
        Message {
            header: MessageHeader { magic: 0 },
            body: MessageBody::ChecksumReport(ChecksumReport { frame, checksum }),
        }
    }

    #[test]
    fn checksum_report_while_detection_is_off_is_ignored() {
        let mut protocol = running_protocol(vec![0], 1);
        protocol.handle_message(&checksum_message(1, 0));
        assert!(protocol.pending_checksums.is_empty());
    }

    #[test]
    fn checksum_report_with_extreme_interval_does_not_overflow() {
        let mut protocol = running_protocol(vec![0], 1);
        protocol.desync_detection = DesyncDetection::On { interval: u32::MAX };
        for frame in 0..MAX_CHECKSUM_HISTORY_SIZE as Frame {
            protocol.pending_checksums.insert(frame, 0);
        }
        protocol.handle_message(&checksum_message(0, 0));
        assert!(protocol.pending_checksums.contains_key(&0));
    }

    #[test]
    fn checksum_report_for_negative_frame_is_ignored() {
        let mut protocol = running_protocol(vec![0], 1);
        protocol.desync_detection = DesyncDetection::On { interval: 1 };
        protocol.handle_message(&checksum_message(NULL_FRAME, 0));
        assert!(protocol.pending_checksums.is_empty());
    }

    #[test]
    fn extreme_round_trip_time_does_not_overflow_frame_advantage() {
        let mut protocol = running_protocol(vec![0], 1);
        protocol.last_recv_frame = 1;
        protocol.round_trip_time = u128::MAX;
        protocol.update_local_frame_advantage(0);
        assert!(protocol.local_frame_advantage > 0);
        assert!(protocol.local_frame_advantage < i32::MAX);
    }

    #[test]
    fn per_player_input_decode_is_bounded() {
        let input = InputBytes {
            frame: 0,
            // A Vec length prefix of u64::MAX with no payload.
            bytes: u64::MAX.to_le_bytes().to_vec(),
        };
        assert!(input.to_player_inputs::<AllocConfig>(1).is_err());
    }

    #[test]
    fn oversized_decoded_input_stream_is_dropped() {
        let mut protocol = running_protocol(vec![0], 1);
        let blank = blank_input(&protocol);
        let inputs: Vec<Vec<u8>> = (0..129).map(test_input).collect();
        let msg = input_message(Input {
            peer_connect_status: vec![ConnectionStatus::default(); 1],
            disconnect_requested: false,
            start_frame: 0,
            ack_frame: NULL_FRAME,
            base_frame: NULL_FRAME,
            bytes: encode(&blank, inputs.iter()),
        });

        protocol.handle_message(&msg);

        assert_eq!(protocol.last_recv_frame, NULL_FRAME);
        assert!(protocol.event_queue.is_empty());
    }

    #[test]
    fn network_stats_survive_a_backward_clock() {
        let mut protocol = running_protocol(vec![0], 1);
        protocol.stats_start_time = u128::MAX;
        assert!(matches!(
            protocol.network_stats(),
            Err(GgrsError::NotEnoughData)
        ));
    }

    #[test]
    fn malformed_messages_do_not_panic() {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let mut state = 0x1234_5678u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        for _ in 0..2000 {
            let mut protocol = running_protocol(vec![0], 1);
            let statuses = match next() % 3 {
                0 => Vec::new(),
                1 => vec![ConnectionStatus::default()],
                _ => vec![
                    ConnectionStatus {
                        disconnected: next() % 2 == 0,
                        last_frame: next() as i32,
                    };
                    2
                ],
            };
            let bytes: Vec<u8> = (0..(next() % 32)).map(|_| next() as u8).collect();
            let body = match next() % 8 {
                0 => MessageBody::Input(Input {
                    peer_connect_status: statuses,
                    disconnect_requested: next() % 2 == 0,
                    start_frame: next() as i32,
                    ack_frame: next() as i32,
                    base_frame: next() as i32,
                    bytes,
                }),
                1 => MessageBody::InputAck(InputAck {
                    ack_frame: next() as i32,
                }),
                2 => MessageBody::QualityReport(QualityReport {
                    frame_advantage: next() as i16,
                    ping: next() as u128,
                }),
                3 => MessageBody::QualityReply(QualityReply {
                    pong: next() as u128,
                }),
                4 => MessageBody::ChecksumReport(ChecksumReport {
                    frame: next() as i32,
                    checksum: next() as u128,
                }),
                5 => MessageBody::SyncRequest(SyncRequest {
                    random_request: next() as u32,
                }),
                6 => MessageBody::SyncReply(SyncReply {
                    random_reply: next() as u32,
                }),
                _ => MessageBody::KeepAlive,
            };
            let message = Message {
                header: MessageHeader { magic: 0 },
                body,
            };
            let result = catch_unwind(AssertUnwindSafe(|| protocol.handle_message(&message)));
            assert!(result.is_ok(), "malformed message panicked: {message:?}");
        }
    }

    #[test]
    fn input_packet_with_short_connection_status_is_dropped() {
        let mut protocol = running_protocol(vec![0], 2);
        let msg = input_message(Input {
            peer_connect_status: Vec::new(),
            disconnect_requested: false,
            start_frame: 0,
            ack_frame: NULL_FRAME,
            base_frame: NULL_FRAME,
            bytes: Vec::new(),
        });

        protocol.handle_message(&msg);

        assert_eq!(protocol.last_recv_frame, NULL_FRAME);
        assert!(protocol.event_queue.is_empty());
    }

    #[test]
    fn input_packet_without_reference_frame_is_ignored() {
        let mut protocol = running_protocol(vec![0], 2);
        let frame_zero = bincode::serialize(&TestInput { inp: 7 }).unwrap();
        protocol.recv_inputs.insert(
            0,
            InputBytes {
                frame: 0,
                bytes: frame_zero,
            },
        );
        protocol.last_recv_frame = 0;
        let msg = input_message(Input {
            peer_connect_status: vec![ConnectionStatus::default(); 2],
            disconnect_requested: false,
            start_frame: 2,
            ack_frame: NULL_FRAME,
            base_frame: 1,
            bytes: Vec::new(),
        });

        protocol.handle_message(&msg);

        assert!(!protocol.recv_inputs.contains_key(&2));
        assert!(protocol.event_queue.is_empty());
    }

    fn blank_input(protocol: &UdpProtocol<TestConfig>) -> Vec<u8> {
        protocol.recv_inputs[&NULL_FRAME].bytes.clone()
    }

    fn test_input(inp: u8) -> Vec<u8> {
        bincode::serialize(&TestInput { inp }).unwrap()
    }

    #[test]
    fn resent_first_inputs_are_accepted() {
        // Until the sender hears our first ack, it resends everything from its first input, still
        // encoded against the blank input. With input delay, its first input is not frame 0.
        let mut protocol = running_protocol(vec![0], 1);
        let blank = blank_input(&protocol);
        let inputs: Vec<Vec<u8>> = (0..3).map(test_input).collect();
        for n in 1..=3 {
            let msg = input_message(Input {
                peer_connect_status: vec![ConnectionStatus::default(); 1],
                disconnect_requested: false,
                start_frame: 2, // as if input_delay = 2
                ack_frame: NULL_FRAME,
                base_frame: NULL_FRAME,
                bytes: encode(&blank, inputs[..n].iter()),
            });
            protocol.handle_message(&msg);
            assert_eq!(protocol.last_recv_frame, 1 + n as Frame);
            // each new frame is reported once, resent ones are skipped
            assert_eq!(protocol.event_queue.len(), n);
        }
    }

    #[test]
    fn inputs_encoded_against_an_old_ack_are_accepted() {
        // The sender encodes against the last input we acked that it has heard about, which is a
        // round trip old. On a slow connection that is many frames back.
        let mut protocol = running_protocol(vec![0], 1);
        let mut previous = blank_input(&protocol);
        for frame in 0..=20 {
            let input = test_input(frame as u8);
            let msg = input_message(Input {
                peer_connect_status: vec![ConnectionStatus::default(); 1],
                disconnect_requested: false,
                start_frame: frame,
                ack_frame: NULL_FRAME,
                base_frame: frame - 1,
                bytes: encode(&previous, [&input].into_iter()),
            });
            protocol.handle_message(&msg);
            previous = input;
        }

        // the sender last heard our ack for frame 20, and keeps sending everything after it
        let inputs: Vec<Vec<u8>> = (21..=41).map(test_input).collect();
        for n in 1..=inputs.len() {
            let msg = input_message(Input {
                peer_connect_status: vec![ConnectionStatus::default(); 1],
                disconnect_requested: false,
                start_frame: 21,
                ack_frame: NULL_FRAME,
                base_frame: 20,
                bytes: encode(&test_input(20), inputs[..n].iter()),
            });
            protocol.handle_message(&msg);
        }
        assert_eq!(protocol.last_recv_frame, 41);
        // inputs before the sender's base frame are no longer needed
        assert_eq!(protocol.recv_inputs.keys().min(), Some(&20));
    }

    #[test]
    fn input_packet_with_invalid_base_frame_is_dropped() {
        let mut protocol = running_protocol(vec![0], 1);
        let blank = blank_input(&protocol);
        let msg = input_message(Input {
            peer_connect_status: vec![ConnectionStatus::default(); 1],
            disconnect_requested: false,
            start_frame: 2,
            ack_frame: NULL_FRAME,
            base_frame: 0,
            bytes: encode(&blank, [test_input(1)].iter()),
        });

        protocol.handle_message(&msg);

        assert_eq!(protocol.last_recv_frame, NULL_FRAME);
        assert!(protocol.event_queue.is_empty());
    }

    #[test]
    fn input_packet_jumping_far_ahead_is_dropped() {
        let mut protocol = running_protocol(vec![0], 1);
        let blank = blank_input(&protocol);
        protocol.recv_inputs.insert(
            0,
            InputBytes {
                frame: 0,
                bytes: blank.clone(),
            },
        );
        protocol.last_recv_frame = 0;

        let msg = input_message(Input {
            peer_connect_status: vec![ConnectionStatus::default(); 1],
            disconnect_requested: false,
            start_frame: 100_000,
            ack_frame: NULL_FRAME,
            base_frame: 0,
            bytes: encode(&blank, [test_input(1)].iter()),
        });

        protocol.handle_message(&msg);

        assert_eq!(protocol.last_recv_frame, 0);
        assert!(protocol.event_queue.is_empty());
    }

    #[test]
    fn input_packet_that_overflows_frame_number_is_dropped() {
        let mut protocol = running_protocol(vec![0], 1);
        let blank = blank_input(&protocol);
        let base_frame = i32::MAX - 1;
        protocol.recv_inputs.insert(
            base_frame,
            InputBytes {
                frame: base_frame,
                bytes: blank.clone(),
            },
        );
        protocol.last_recv_frame = base_frame;

        let inputs: Vec<Vec<u8>> = (0..2).map(test_input).collect();
        let msg = input_message(Input {
            peer_connect_status: vec![ConnectionStatus::default(); 1],
            disconnect_requested: false,
            start_frame: i32::MAX,
            ack_frame: NULL_FRAME,
            base_frame,
            bytes: encode(&blank, inputs.iter()),
        });

        protocol.handle_message(&msg);

        assert_eq!(protocol.last_recv_frame, base_frame);
        assert!(protocol.event_queue.is_empty());
    }

    #[test]
    fn input_packet_with_wrong_player_byte_shape_is_dropped() {
        let mut protocol = running_protocol(vec![0, 1], 2);
        let blank = blank_input(&protocol);
        let decoded_inputs = [vec![1_u8]];
        let encoded = encode(&blank, decoded_inputs.iter());
        let msg = input_message(Input {
            peer_connect_status: vec![ConnectionStatus::default(); 2],
            disconnect_requested: false,
            start_frame: 0,
            ack_frame: NULL_FRAME,
            base_frame: NULL_FRAME,
            bytes: encoded,
        });

        protocol.handle_message(&msg);

        assert_eq!(protocol.last_recv_frame, NULL_FRAME);
        assert!(protocol.event_queue.is_empty());
    }
}
