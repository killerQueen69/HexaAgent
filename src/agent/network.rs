//! MQTT connection worker and bounded event delivery to the agent.
use super::{
    HA_STATUS, Message, MqttStatus, Q, custom_commands, inbound_notify, playback, plugin_mqtt,
};
use crate::{
    logging::{RetryLog, log},
    mqtt_config::Config,
};
use rumqttc::{
    Client, ConnectionError, Error as MqttBytesError, Event, Incoming, LastWill, MqttOptions,
    Outgoing, PublishOptions, QoS, StateError, TlsError,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const NETWORK_INBOX: usize = 16;

pub(super) struct Network {
    pub(super) client: Client,
    inbox: mpsc::Receiver<Message>,
    stop: Arc<AtomicBool>,
    online: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    generation: u64,
    availability: String,
}

impl Network {
    pub(super) fn stop(&self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            if self.online.load(Ordering::Acquire) {
                // This is the only QoS 0 publish. Its outgoing event indicates the
                // write has flushed. Closing the connection also triggers the will.
                let _ = self.client.try_publish(
                    &self.availability,
                    "offline",
                    PublishOptions::new(QoS::AtMostOnce).retained(),
                );
            } else {
                let _ = self.client.try_disconnect_now();
            }
            if let Some(worker) = &self.worker {
                worker.thread().unpark();
            }
        }
    }

    pub(super) fn wake(&self) {
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub(super) fn is_online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    pub(super) fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(thread::JoinHandle::is_finished)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn join(&mut self) -> thread::Result<()> {
        self.worker.take().map_or(Ok(()), thread::JoinHandle::join)
    }

    pub(super) fn take_overflow(&self) -> bool {
        self.overflow.swap(false, Ordering::AcqRel)
    }

    pub(super) fn try_recv(&self) -> Result<Message, mpsc::TryRecvError> {
        self.inbox.try_recv()
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ExitNotice {
    generation: u64,
    tx: mpsc::Sender<Message>,
}

impl Drop for ExitNotice {
    fn drop(&mut self) {
        let _ = self.tx.send(Message::NetworkStopped(self.generation));
    }
}

fn forward_network(
    inbox: &mpsc::SyncSender<Message>,
    wake: &mpsc::Sender<Message>,
    generation: u64,
    overflow: &AtomicBool,
    message: Message,
) -> bool {
    match inbox.try_send(message) {
        Ok(()) => wake.send(Message::NetworkReady(generation)).is_ok(),
        Err(mpsc::TrySendError::Full(_)) => {
            overflow.store(true, Ordering::Release);
            false
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

fn is_transient_error(err: &ConnectionError) -> bool {
    matches!(
        err,
        ConnectionError::Io(_)
            | ConnectionError::NetworkTimeout
            | ConnectionError::FlushTimeout
            | ConnectionError::MqttState(
                StateError::Io(_)
                    | StateError::AwaitPingResp
                    | StateError::ConnectionAborted
                    | StateError::Deserialization(MqttBytesError::Io(_))
            )
            | ConnectionError::Tls(TlsError::Io(_))
    )
}

// Old generations cannot authorize unmute after a settings change.
pub(super) fn start_network(
    path: &Path,
    cfg: &Config,
    set_topic: &str,
    power_topic: Option<&str>,
    availability: &str,
    generation: u64,
    tx: mpsc::Sender<Message>,
) -> (Network, MqttStatus) {
    let host = if cfg.host.is_empty() {
        "localhost"
    } else {
        &cfg.host
    };
    let mut options = MqttOptions::new(format!("hexa-agent-{}", cfg.node), (host, cfg.port.max(1)));
    if !cfg.username.is_empty() {
        options.set_credentials(cfg.username.clone(), cfg.password.clone());
    }
    options.set_keep_alive(30).set_clean_session(true);
    options.set_last_will(LastWill::new(availability, "offline", Q, true));
    let mut status = MqttStatus::for_config(cfg);
    if status == MqttStatus::Connecting {
        match cfg.transport(path) {
            Ok(transport) => {
                options.set_transport(transport);
            }
            Err(error) => {
                log(path, &format!("MQTT configuration: {error:#}"));
                status = MqttStatus::ConnectionFailed;
            }
        }
    }
    let (client, connection) = Client::builder(options).capacity(64).build();
    let (inbox_tx, inbox) = mpsc::sync_channel(NETWORK_INBOX);
    let mut network = Network {
        client,
        inbox,
        stop: Arc::new(AtomicBool::new(false)),
        online: Arc::new(AtomicBool::new(false)),
        overflow: Arc::new(AtomicBool::new(false)),
        worker: None,
        generation,
        availability: availability.to_owned(),
    };
    // A new install remains local-only until the user enters a broker.
    if status != MqttStatus::Connecting {
        return (network, status);
    }
    let stop = network.stop.clone();
    let online_flag = network.online.clone();
    let overflow = network.overflow.clone();
    let log_path = path.to_owned();
    let set_topic = set_topic.to_owned();
    let playback_topic = format!("hexa-agent/{}/playback/set", cfg.node);
    let notify_topic = inbound_notify::InboundNotify::enabled(cfg)
        .then(|| format!("hexa-agent/{}/notify/send", cfg.node));
    let commands_topic = custom_commands::CustomCommands::enabled(cfg)
        .then(|| format!("hexa-agent/{}/commands/set", cfg.node));
    let plugin_prefix = format!("hexa-agent/{}/plugin/", cfg.node);
    let power_topic = power_topic.map(str::to_owned);
    network.worker = Some(thread::spawn(move || {
        let exit_notice = ExitNotice { generation, tx };
        let mut connection = connection;
        let forward =
            |message| forward_network(&inbox_tx, &exit_notice.tx, generation, &overflow, message);
        let mut backoff = 1u64;
        let mut online = false;
        let mut connection_log = RetryLog::default();
        let mut stop_deadline = None;
        loop {
            let event = if stop.load(Ordering::Acquire) {
                if !online {
                    break;
                }
                let deadline =
                    *stop_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                connection.recv_timeout(remaining).ok()
            } else {
                connection.recv().ok()
            };
            if stop.load(Ordering::Acquire) {
                match event {
                    Some(Ok(Event::Outgoing(Outgoing::Publish(0)))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                }
            }
            match event {
                Some(Ok(event)) => {
                    if matches!(&event, Event::Incoming(Incoming::ConnAck(_))) {
                        backoff = 1;
                        online = true;
                        online_flag.store(true, Ordering::Release);
                        connection_log.recovered();
                    }
                    let relevant = match &event {
                        Event::Incoming(Incoming::ConnAck(_) | Incoming::SubAck(_))
                        | Event::Outgoing(Outgoing::Subscribe(_)) => true,
                        Event::Incoming(Incoming::Publish(p)) => match p.topic.as_ref() {
                            topic if topic == HA_STATUS.as_bytes() => {
                                !p.retain && p.payload.as_ref() == b"online"
                            }
                            topic if topic == set_topic.as_bytes() => {
                                !p.retain && matches!(p.payload.as_ref(), b"ON" | b"OFF")
                            }
                            topic if topic == playback_topic.as_bytes() => {
                                !p.retain
                                    && p.payload.len() <= 32
                                    && playback::parse(&p.payload).is_some()
                            }
                            topic
                                if power_topic
                                    .as_ref()
                                    .is_some_and(|power| topic == power.as_bytes()) =>
                            {
                                !p.retain && p.payload.len() <= 128
                            }
                            topic
                                if notify_topic
                                    .as_ref()
                                    .is_some_and(|notify| topic == notify.as_bytes()) =>
                            {
                                !p.retain && p.payload.len() <= inbound_notify::MAX_PAYLOAD_BYTES
                            }
                            topic
                                if commands_topic
                                    .as_ref()
                                    .is_some_and(|cmds| topic == cmds.as_bytes()) =>
                            {
                                !p.retain && p.payload.len() <= custom_commands::MAX_PAYLOAD_BYTES
                            }
                            topic
                                if topic.starts_with(plugin_prefix.as_bytes())
                                    && topic.ends_with(b"/set") =>
                            {
                                !p.retain
                                    && p.payload.len() <= plugin_mqtt::MAX_COMMAND_PAYLOAD_BYTES
                            }
                            _ => false,
                        },
                        _ => false,
                    };
                    if relevant && !forward(Message::Mqtt(generation, event)) {
                        break;
                    }
                }
                Some(Err(err)) => {
                    let was_online = online;
                    online = false;
                    online_flag.store(false, Ordering::Release);
                    let transient = is_transient_error(&err);
                    if transient && was_online {
                        if !forward(Message::Disconnected(generation, MqttStatus::Connecting)) {
                            break;
                        }
                        if !stop.load(Ordering::Acquire) {
                            thread::park_timeout(Duration::from_secs(1));
                        }
                        backoff = 2;
                    } else {
                        connection_log
                            .failure(&log_path, format_args!("MQTT connection failed: {err}"));
                        let status = if transient {
                            MqttStatus::Unreachable
                        } else {
                            MqttStatus::ConnectionFailed
                        };
                        if !forward(Message::Disconnected(generation, status)) {
                            break;
                        }
                        if !stop.load(Ordering::Acquire) {
                            thread::park_timeout(Duration::from_secs(backoff));
                        }
                        backoff = (backoff * 2).min(30);
                    }
                }
                None => break,
            }
        }
        online_flag.store(false, Ordering::Release);
    }));
    (network, status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Command;
    use anyhow::Result;
    use rumqttc::SubscribeFilter;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    fn read_packet(stream: &mut impl Read) -> Result<(u8, Vec<u8>)> {
        let mut header = [0; 2];
        stream.read_exact(&mut header)?;
        anyhow::ensure!(header[1] < 128, "Unexpected fixture packet length");
        let mut body = vec![0; usize::from(header[1])];
        stream.read_exact(&mut body)?;
        Ok((header[0], body))
    }

    fn accept_broker(listener: &TcpListener) -> Result<TcpStream> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        Ok(stream)
    }

    #[test]
    fn network_queue_keeps_local_commands_admissible_at_capacity() {
        let (inbox, events) = mpsc::sync_channel(NETWORK_INBOX);
        let (wake, messages) = mpsc::channel();
        let overflow = AtomicBool::new(false);
        for _ in 0..NETWORK_INBOX {
            assert!(forward_network(
                &inbox,
                &wake,
                1,
                &overflow,
                Message::Disconnected(1, MqttStatus::Unreachable)
            ));
        }
        assert!(!forward_network(
            &inbox,
            &wake,
            1,
            &overflow,
            Message::Disconnected(1, MqttStatus::Unreachable)
        ));
        assert!(overflow.load(Ordering::Acquire));
        wake.send(Message::Local(Command::Mute)).unwrap();
        assert_eq!(events.try_iter().count(), NETWORK_INBOX);
        let notices: Vec<_> = messages.try_iter().collect();
        assert_eq!(notices.len(), NETWORK_INBOX + 1);
        assert!(matches!(
            notices.last(),
            Some(Message::Local(Command::Mute))
        ));
    }

    #[test]
    fn network_exchanges_subscription_and_offline_with_loopback_broker() -> Result<()> {
        use std::io::Write;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let cfg = Config {
            host: "127.0.0.1".into(),
            port: listener.local_addr()?.port(),
            tls: false,
            ..Config::default()
        };
        let (wake, notices) = mpsc::channel();
        let path =
            std::env::temp_dir().join(format!("hexa-agent-mqtt-{}.toml", std::process::id()));
        let availability = "hexa-agent/test/availability";
        let set_topic = "hexa-agent/test/set";
        let power_topic = "hexa-agent/test/power/set";
        let (mut network, status) = start_network(
            &path,
            &cfg,
            set_topic,
            Some(power_topic),
            availability,
            42,
            wake,
        );
        assert_eq!(status, MqttStatus::Connecting);
        let mut broker = accept_broker(&listener)?;
        assert_eq!(read_packet(&mut broker)?.0, 0x10); // CONNECT
        broker.write_all(&[0x20, 2, 0, 0])?; // Successful CONNACK
        let receive = || -> Result<Message> {
            assert!(matches!(
                notices.recv_timeout(Duration::from_secs(3))?,
                Message::NetworkReady(42)
            ));
            Ok(network.try_recv()?)
        };
        assert!(matches!(
            receive()?,
            Message::Mqtt(42, Event::Incoming(Incoming::ConnAck(_)))
        ));
        let topics = [
            SubscribeFilter::new(set_topic.into(), Q),
            SubscribeFilter::new(HA_STATUS.into(), Q),
            SubscribeFilter::new(power_topic.into(), QoS::AtMostOnce),
        ];
        network.client.try_subscribe_many(topics)?;
        let (header, body) = read_packet(&mut broker)?;
        assert_eq!(header, 0x82); // SUBSCRIBE
        broker.write_all(&[0x90, 5, body[0], body[1], 1, 1, 0])?; // SUBACK
        assert!(matches!(
            receive()?,
            Message::Mqtt(42, Event::Outgoing(Outgoing::Subscribe(_)))
        ));
        assert!(matches!(
            receive()?,
            Message::Mqtt(42, Event::Incoming(Incoming::SubAck(_)))
        ));
        let mut publish = vec![0x30, (2 + set_topic.len() + 3) as u8];
        publish.extend_from_slice(&(set_topic.len() as u16).to_be_bytes());
        publish.extend_from_slice(set_topic.as_bytes());
        publish.extend_from_slice(b"OFF");
        broker.write_all(&publish)?;
        assert!(matches!(
            receive()?,
            Message::Mqtt(42, Event::Incoming(Incoming::Publish(message)))
                if message.topic == set_topic && message.payload.as_ref() == b"OFF"
        ));
        let mut publish = vec![0x31, (2 + power_topic.len() + 2) as u8];
        publish.extend_from_slice(&(power_topic.len() as u16).to_be_bytes());
        publish.extend_from_slice(power_topic.as_bytes());
        publish.extend_from_slice(b"{}");
        broker.write_all(&publish)?;
        publish[0] = 0x30;
        broker.write_all(&publish)?;
        assert!(matches!(
            receive()?,
            Message::Mqtt(42, Event::Incoming(Incoming::Publish(message)))
                if message.topic == power_topic && !message.retain
        ));
        let plugin_topic = format!("hexa-agent/{}/plugin/hexaflow/rules_active/set", cfg.node);
        let mut plugin_pub = vec![0x30, (2 + plugin_topic.len() + 3) as u8];
        plugin_pub.extend_from_slice(&(plugin_topic.len() as u16).to_be_bytes());
        plugin_pub.extend_from_slice(plugin_topic.as_bytes());
        plugin_pub.extend_from_slice(b"OFF");
        broker.write_all(&plugin_pub)?;
        assert!(matches!(
            receive()?,
            Message::Mqtt(42, Event::Incoming(Incoming::Publish(message)))
                if message.topic == plugin_topic && message.payload.as_ref() == b"OFF"
        ));
        network.stop();
        let (header, body) = read_packet(&mut broker)?;
        assert_eq!(header, 0x31); // Retained QoS 0 PUBLISH
        assert_eq!(&body[2..2 + availability.len()], availability.as_bytes());
        assert_eq!(&body[2 + availability.len()..], b"offline");
        assert!(matches!(
            notices.recv_timeout(Duration::from_secs(3))?,
            Message::NetworkStopped(42)
        ));
        network.join().expect("network worker completed");
        Ok(())
    }

    #[test]
    fn network_sends_credentials_and_reports_rejected_connection() -> Result<()> {
        use std::io::Write;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let cfg = Config {
            host: "127.0.0.1".into(),
            port: listener.local_addr()?.port(),
            username: "mqtt-user".into(),
            password: "mqtt-secret".into(),
            tls: false,
            ..Config::default()
        };
        let (wake, notices) = mpsc::channel();
        let path =
            std::env::temp_dir().join(format!("hexa-agent-mqtt-auth-{}.toml", std::process::id()));
        let (mut network, status) = start_network(
            &path,
            &cfg,
            "hexa-agent/test/set",
            None,
            "hexa-agent/test/availability",
            7,
            wake,
        );
        assert_eq!(status, MqttStatus::Connecting);
        let mut broker = accept_broker(&listener)?;
        let (packet_type, connect_body) = read_packet(&mut broker)?;
        assert_eq!(packet_type, 0x10); // CONNECT
        assert!(
            connect_body
                .windows(b"mqtt-user".len())
                .any(|w| w == b"mqtt-user")
        );
        assert!(
            connect_body
                .windows(b"mqtt-secret".len())
                .any(|w| w == b"mqtt-secret")
        );
        // CONNACK with return code 5 (Not Authorized)
        broker.write_all(&[0x20, 2, 0, 5])?;
        assert!(matches!(
            notices.recv_timeout(Duration::from_secs(3))?,
            Message::NetworkReady(7)
        ));
        assert!(matches!(
            network.try_recv()?,
            Message::Disconnected(7, MqttStatus::ConnectionFailed)
        ));
        network.stop();
        assert!(matches!(
            notices.recv_timeout(Duration::from_secs(3))?,
            Message::NetworkStopped(7)
        ));
        network.join().expect("network worker completed");
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    #[test]
    fn transient_mqtt_errors_are_classified_correctly() {
        let reset = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(is_transient_error(&ConnectionError::NetworkTimeout));
        assert!(is_transient_error(&ConnectionError::MqttState(
            StateError::AwaitPingResp
        )));
        assert!(is_transient_error(&ConnectionError::MqttState(
            StateError::ConnectionAborted
        )));
        assert!(is_transient_error(&ConnectionError::MqttState(
            StateError::Deserialization(MqttBytesError::Io(reset))
        )));
        assert!(!is_transient_error(&ConnectionError::ConnectionRefused(
            rumqttc::ConnectReturnCode::NotAuthorized
        )));
    }
}
