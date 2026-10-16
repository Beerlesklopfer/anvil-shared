//! Der Transport des Tongs-Bus — `Anvil/tongsbus`, Rahmen fester Groesse.
//!
//! Spezifikation: `documentation/architecture/tongs-bus-v1.md` §4 (Studio-Repo).
//! Hier steht NUR der Transport: einen Dienst oeffnen, 512-Byte-Rahmen roh
//! senden und empfangen. Was in einem Rahmen steht — Adressen, Telegramme,
//! Register —, gehoert dem Protokoll (`forge-tongs-bus` in crate-contract),
//! und das kennt diese Kiste nicht.
//!
//! # Warum eigene Dienstgrenzen
//!
//! Die Prozessabbild-Topics oeffnen ihren Dienst mit den Vorgaben der
//! Bibliothek. Fuer den Bus reichen die nicht: JEDER Teilnehmer — anvild, jede
//! Zange, hearth-server, bellowsd — hat einen Publisher UND einen Subscriber
//! auf demselben Dienst, und jeder hoert jeden Rahmen, wie auf einer
//! Busleitung. Die Grenzen stehen deshalb ausdruecklich hier, an EINER Stelle;
//! wer den Dienst zuerst oeffnet, legt sie fest.
//!
//! # Verlust statt Blockade
//!
//! Ein voller Empfangspuffer verliert den Rahmen ([`BackpressureStrategy::DiscardData`],
//! sicherer Ueberlauf). Ein haengender Teilnehmer darf den Bus nie anhalten.
//! Den Verlust faengt das Protokoll ab: Wiederholung bei Zeitueberschreitung
//! und das Telegramm-Fenster (Spezifikation §7, §12) — so wie bei I²C das
//! fehlende ACK das Fehlersignal ist.
//!
//! # Fadenbindung
//!
//! Die Ports der Bibliothek sind nicht `Send`. Ein [`Bus`] gehoert dem Faden,
//! der ihn geoeffnet hat; eine asynchrone Anwendung betreibt ihn in einem
//! eigenen Faden und reicht Rahmen ueber Kanaele weiter.

use iceoryx2::port::backpressure_strategy::BackpressureStrategy;
use iceoryx2::prelude::*;
use iceoryx2::service::builder::{CustomHeaderMarker, CustomPayloadMarker};
use iceoryx2::service::ipc::Service as IpcService;

use crate::{anvil_user_header_type, payload_type_named};

/// Der Dienstname. Ein anvild je Rechner (Spezifikation §17 Q1) — kein
/// Instanzanteil.
pub const SERVICE: &str = "Anvil/tongsbus";

/// Typname des Rahmens. Bewusst nicht `"Anvil"`: siehe [`payload_type_named`].
pub const PAYLOAD_TYPE: &str = "AnvilBus";

/// Feste Rahmengroesse in Byte (Spezifikation §5).
pub const FRAME_SIZE: usize = 512;

/// Hoechstzahl Publisher (= Teilnehmer, die senden).
pub const MAX_PUBLISHERS: usize = 64;
/// Hoechstzahl Subscriber (= Teilnehmer, die hoeren).
pub const MAX_SUBSCRIBERS: usize = 64;
/// Empfangspuffer je Subscriber in Rahmen. Das Telegramm-Fenster (32) ist
/// die Haelfte davon.
pub const SUBSCRIBER_BUFFER: usize = 64;
/// Keine Historie: ein spaeter Hinzukommender bekommt keine alten Rahmen.
pub const HISTORY: usize = 0;

// Das Telegramm-Fenster (32 Rahmen, forge-tongs-bus) muss doppelt in den
// Empfangspuffer passen, sonst verliert ein langsamer Empfaenger schon im
// ersten Fenster. Beim Uebersetzen geprueft, nicht erst im Test.
const _: () = assert!(SUBSCRIBER_BUFFER >= 2 * 32);
const _: () = assert!(FRAME_SIZE == 512);

/// Ein 512-Byte-Rahmen, roh.
pub type RawFrame = [u8; FRAME_SIZE];

type BusService = iceoryx2::service::port_factory::publish_subscribe::PortFactory<
    IpcService,
    [CustomPayloadMarker],
    CustomHeaderMarker,
>;
type BusPublisher =
    iceoryx2::port::publisher::Publisher<IpcService, [CustomPayloadMarker], CustomHeaderMarker>;
type BusSubscriber =
    iceoryx2::port::subscriber::Subscriber<IpcService, [CustomPayloadMarker], CustomHeaderMarker>;

/// Was beim Oeffnen oder Senden schiefgehen kann — mit der Ursache der
/// Bibliothek als Text, damit niemand raten muss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusError {
    Node(String),
    ServiceName(String),
    /// Der Dienst existiert mit anderem Typ — ein Peer mit anderem Layout.
    IncompatibleType(String),
    Service(String),
    Publisher(String),
    Subscriber(String),
    Send(String),
    Receive(String),
}

impl core::fmt::Display for BusError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BusError::Node(e) => write!(f, "Tongs-Bus: Knoten nicht angelegt: {e}"),
            BusError::ServiceName(e) => write!(f, "Tongs-Bus: Dienstname ungueltig: {e}"),
            BusError::IncompatibleType(e) => write!(
                f,
                "Tongs-Bus: '{SERVICE}' existiert mit anderem Typ — ein Peer mit \
                 anderem Rahmenlayout oder anderer Bibliotheksfassung: {e}"
            ),
            BusError::Service(e) => write!(f, "Tongs-Bus: Dienst nicht geoeffnet: {e}"),
            BusError::Publisher(e) => write!(f, "Tongs-Bus: Publisher nicht angelegt: {e}"),
            BusError::Subscriber(e) => write!(f, "Tongs-Bus: Subscriber nicht angelegt: {e}"),
            BusError::Send(e) => write!(f, "Tongs-Bus: Senden gescheitert: {e}"),
            BusError::Receive(e) => write!(f, "Tongs-Bus: Empfangen gescheitert: {e}"),
        }
    }
}

impl std::error::Error for BusError {}

/// Ein Teilnehmer am Transport: ein Knoten, ein Publisher, ein Subscriber.
pub struct Bus {
    // Reihenfolge = Abbaureihenfolge: erst die Ports, dann der Dienst, dann
    // der Knoten.
    publisher: BusPublisher,
    subscriber: BusSubscriber,
    _service: BusService,
    _node: Node<IpcService>,
}

impl Bus {
    /// Den Bus oeffnen; `node_name` erscheint in den Werkzeugen der
    /// Bibliothek (z. B. `"ForgeIEC/tongs/<segment>"`, `"ForgeIEC/anvild"`).
    pub fn open(node_name: &str) -> Result<Bus, BusError> {
        Self::open_with_config(node_name, Config::global_config())
    }

    /// Wie [`Bus::open`], mit eigener Konfiguration der Bibliothek — fuer
    /// Tests und Integrationsproben, die nicht in die Registry eines
    /// laufenden anvild greifen duerfen (anderer Benutzer, 0700).
    pub fn open_with_config(node_name: &str, config: &Config) -> Result<Bus, BusError> {
        let mut builder = NodeBuilder::new().config(config);
        if !node_name.is_empty() {
            let n = NodeName::new(node_name).map_err(|e| BusError::Node(format!("{e:?}")))?;
            builder = builder.name(&n);
        }
        let node = builder
            .create::<IpcService>()
            .map_err(|e| BusError::Node(format!("{e:?}")))?;
        Self::open_on(node)
    }

    fn open_on(node: Node<IpcService>) -> Result<Bus, BusError> {
        let name =
            ServiceName::new(SERVICE).map_err(|e| BusError::ServiceName(format!("{e:?}")))?;
        let payload = payload_type_named(PAYLOAD_TYPE, FRAME_SIZE);
        let header = anvil_user_header_type();
        // SAFETY: wie open_anvil_service — der Typ ist vollstaendig durch die
        // FixedSize-Angabe (FRAME_SIZE Byte, Ausrichtung 1) und den leeren
        // Kopf beschrieben.
        let service = unsafe {
            node.service_builder(&name)
                .publish_subscribe::<[CustomPayloadMarker]>()
                .user_header::<CustomHeaderMarker>()
                .__internal_set_payload_type_details(&payload)
                .__internal_set_user_header_type_details(&header)
                .max_publishers(MAX_PUBLISHERS)
                .max_subscribers(MAX_SUBSCRIBERS)
                .subscriber_max_buffer_size(SUBSCRIBER_BUFFER)
                .history_size(HISTORY)
                .enable_safe_overflow(true)
                .open_or_create()
        }
        .map_err(|e| {
            let msg = format!("{e:?}");
            if msg.contains("IncompatibleTypes") {
                BusError::IncompatibleType(msg)
            } else {
                BusError::Service(msg)
            }
        })?;
        let publisher = service
            .publisher_builder()
            .backpressure_strategy(BackpressureStrategy::DiscardData)
            .create()
            .map_err(|e| BusError::Publisher(format!("{e:?}")))?;
        let subscriber = service
            .subscriber_builder()
            .create()
            .map_err(|e| BusError::Subscriber(format!("{e:?}")))?;
        Ok(Bus {
            publisher,
            subscriber,
            _service: service,
            _node: node,
        })
    }

    /// Einen Rahmen an alle senden. `Ok` heisst: abgegeben — nicht, dass
    /// jemand ihn bekommen hat (siehe Modulkopf).
    pub fn send(&self, frame: &RawFrame) -> Result<(), BusError> {
        // SAFETY: custom payload — ein Element des FixedSize-Typs =
        // FRAME_SIZE Byte, wie in anvil_publish.
        let mut sample = unsafe { self.publisher.loan_custom_payload(1) }
            .map_err(|e| BusError::Send(format!("{e:?}")))?;
        let dst = sample.payload_mut();
        if dst.len() != FRAME_SIZE {
            return Err(BusError::Send(format!(
                "geliehener Rahmen hat {} statt {FRAME_SIZE} Byte",
                dst.len()
            )));
        }
        // SAFETY: dst ist FRAME_SIZE Marker zu je einem Byte gross (oben geprueft).
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), dst.as_mut_ptr() as *mut u8, FRAME_SIZE);
        }
        let sample = unsafe { sample.assume_init() };
        sample
            .send()
            .map(|_| ())
            .map_err(|e| BusError::Send(format!("{e:?}")))
    }

    /// Den naechsten Rahmen holen, falls einer da ist. Der Teilnehmer hoert
    /// auch seine eigenen Rahmen; sie auszusortieren ist Sache des
    /// Protokolls (`src` = eigene Adresse, Spezifikation §4).
    pub fn receive(&self) -> Result<Option<RawFrame>, BusError> {
        // SAFETY: custom payload receive — 1 Element = FRAME_SIZE Byte.
        match unsafe { self.subscriber.receive_custom_payload() } {
            Ok(Some(sample)) => {
                let markers = sample.payload();
                let mut out = [0u8; FRAME_SIZE];
                let n = markers.len().min(FRAME_SIZE);
                // SAFETY: n Byte lesbar (Marker zu je einem Byte), out hat FRAME_SIZE.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        markers.as_ptr() as *const u8,
                        out.as_mut_ptr(),
                        n,
                    );
                }
                Ok(Some(out))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(BusError::Receive(format!("{e:?}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eigene Wurzel und eigenes Praefix, wie supervisor_tests: das globale
    /// Verwaltungssegment eines laufenden Daemons (anderer Benutzer, 0700)
    /// darf ein Test nie anfassen — dort scheitert schon der Knoten.
    fn private_config(tag: &str) -> Config {
        let root =
            std::env::temp_dir().join(format!("anvil-bus-test-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let with_slash = format!("{}/", root.to_str().unwrap());
        let mut cfg = Config::default();
        cfg.global
            .set_root_path(&iceoryx2::prelude::Path::new(with_slash.as_bytes()).unwrap());
        cfg.global.prefix = FileName::new(format!("iox2bus{tag}_").as_bytes()).unwrap();
        cfg
    }

    /// Zwei Teilnehmer, ein Rahmen hin, beide hoeren ihn — einer davon ist der
    /// Sender selbst.
    #[test]
    fn a_frame_reaches_every_participant() {
        let cfg = private_config("rt");
        let a = Bus::open_with_config("ForgeIEC/test/bus-a", &cfg).expect("a oeffnet");
        let b = Bus::open_with_config("ForgeIEC/test/bus-b", &cfg).expect("b oeffnet");
        let mut f = [0u8; FRAME_SIZE];
        f[0] = 1;
        f[1] = 0x21;
        f[511] = 0xAB;
        a.send(&f).expect("senden");
        let got_b = b
            .receive()
            .expect("b empfaengt")
            .expect("b hat einen Rahmen");
        assert_eq!(got_b, f);
        let got_a = a
            .receive()
            .expect("a empfaengt")
            .expect("a hoert sich selbst");
        assert_eq!(got_a, f);
        assert!(b.receive().unwrap().is_none());
    }

    /// Ein Teilnehmer, der nie liest, haelt den Sender nicht auf: hundert
    /// Rahmen gehen ohne Fehler und ohne Warten ab, beim Schlaefer bleiben
    /// hoechstens SUBSCRIBER_BUFFER — die neuesten (sicherer Ueberlauf).
    #[test]
    fn a_sleeping_participant_never_blocks_the_bus() {
        let cfg = private_config("bp");
        let sender = Bus::open_with_config("ForgeIEC/test/bus-sender", &cfg).expect("sender");
        let sleeper = Bus::open_with_config("ForgeIEC/test/bus-sleeper", &cfg).expect("sleeper");
        let start = std::time::Instant::now();
        for i in 0..100u8 {
            let mut f = [0u8; FRAME_SIZE];
            f[0] = i;
            sender.send(&f).expect("senden darf nicht scheitern");
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "der Sender hat gewartet"
        );
        let mut got = Vec::new();
        while let Some(f) = sleeper.receive().unwrap() {
            got.push(f[0]);
        }
        assert!(
            got.len() <= SUBSCRIBER_BUFFER,
            "{} Rahmen im Puffer",
            got.len()
        );
        assert_eq!(got.last(), Some(&99), "der neueste Rahmen muss da sein");
    }
}
