//! Headset radio state is distinct from the USB audio endpoint's connection.
//! Unknown observations never override Windows' availability decision.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HeadsetPresence {
    Unknown = 0,
    Available = 1,
    Unavailable = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialQuery {
    HidppAdcMeasurement {
        feature_id: u16,
        unavailable_error: u8,
    },
    /// Reads the connection state of the receiver's Centurion bridge (feature 0x0003).
    CenturionBridgeConnection { device_address: u8 },
}

/// One verified HID interface and its device-specific status interpretation.
#[derive(Clone, Copy)]
pub struct HidPresenceProfile {
    pub model: &'static str,
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub report_length: usize,
    /// Takes the report and the feature index a startup query discovered, if any.
    pub decode: fn(&[u8], Option<u8>) -> Option<HeadsetPresence>,
    pub initial_query: Option<InitialQuery>,
}

impl HidPresenceProfile {
    pub fn matches(&self, vendor_id: u16, product_id: u16, usage_page: u16, usage: u16) -> bool {
        self.vendor_id == vendor_id
            && self.product_id == product_id
            && self.usage_page == usage_page
            && self.usage == usage
    }
}

const HIDPP_LONG_REPORT_ID: u8 = 0x11;
const HIDPP_LONG_REPORT_LENGTH: usize = 20;
const HIDPP_DIRECT_DEVICE_INDEX: u8 = 0xff;
const CENTURION_REPORT_ID: u8 = 0x50;
const CENTURION_REPORT_LENGTH: usize = 64;
const CENTURION_BRIDGE_FEATURE: u16 = 0x0003;

#[path = "presence/devices.rs"]
pub mod devices;

fn decode_adc_flags(flags: u8) -> HeadsetPresence {
    match flags {
        flags if flags & 0x01 == 0 => HeadsetPresence::Unavailable,
        0x01 | 0x03 | 0x07 => HeadsetPresence::Available,
        _ => HeadsetPresence::Unknown,
    }
}

/// Solaar reads these bytes as a connection type nibble and the 12-bit length of a linked-device
/// list, which is empty when the headset is disconnected.
/// This receiver sends `00 00` with the headset off and `00 01` with it on; other values are
/// unseen, so they stay Unknown.
fn decode_bridge_connection(state: [u8; 2]) -> HeadsetPresence {
    match state {
        [0x00, 0x00] => HeadsetPresence::Unavailable,
        [0x00, 0x01] => HeadsetPresence::Available,
        _ => HeadsetPresence::Unknown,
    }
}

/// The message of an unsplit Centurion frame, from the feature index to the end that its
/// length byte (which also counts the flags byte) gives.
fn centurion_message(bytes: &[u8]) -> Option<&[u8]> {
    match bytes {
        // Flags 0x00 marks a frame that is not split into fragments.
        [CENTURION_REPORT_ID, _address, length, 0x00, ..]
            if bytes.len() == CENTURION_REPORT_LENGTH =>
        {
            bytes.get(4..3 + usize::from(*length))
        }
        _ => None,
    }
}

mod windows {
    use super::{
        CENTURION_BRIDGE_FEATURE, CENTURION_REPORT_ID, CENTURION_REPORT_LENGTH,
        HIDPP_DIRECT_DEVICE_INDEX, HIDPP_LONG_REPORT_ID, HIDPP_LONG_REPORT_LENGTH, HeadsetPresence,
        HidPresenceProfile, InitialQuery,
    };
    use async_hid::{AsyncHidRead, AsyncHidWrite, DeviceReaderWriter, HidBackend};
    use smol::channel::{self, Receiver, Sender};
    use smol::stream::StreamExt;
    use smol::{Task, Timer, future};
    use std::future::Future;
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };
    use std::time::Duration;

    // Replies echo this ID; avoid the low IDs other HID++ clients are likeliest to use.
    const HIDPP_SOFTWARE_ID: u8 = 0x0b;
    // shortcut: a slower query can still route once to a dead headset, raise this if that is seen.
    const INITIAL_QUERY_WAIT: Duration = Duration::from_millis(500);
    const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
    const RETRY_DELAY: Duration = Duration::from_secs(2);

    #[derive(Debug)]
    enum HidppReply {
        /// The parameters after the feature index and function.
        Response(Vec<u8>),
        Error(u8),
    }

    /// HID++ long reports, or Centurion frames that carry the same messages to a receiver address.
    #[derive(Debug, Clone, Copy)]
    enum Framing {
        HidppLong,
        Centurion { device_address: u8 },
    }

    impl Framing {
        fn of(query: InitialQuery) -> Self {
            match query {
                InitialQuery::HidppAdcMeasurement { .. } => Self::HidppLong,
                InitialQuery::CenturionBridgeConnection { device_address } => {
                    Self::Centurion { device_address }
                }
            }
        }

        fn report_length(self) -> usize {
            match self {
                Self::HidppLong => HIDPP_LONG_REPORT_LENGTH,
                Self::Centurion { .. } => CENTURION_REPORT_LENGTH,
            }
        }

        /// A function 0 request.
        fn request(self, feature_index: u8, parameters: &[u8]) -> Vec<u8> {
            let mut report = match self {
                Self::HidppLong => vec![HIDPP_LONG_REPORT_ID, HIDPP_DIRECT_DEVICE_INDEX],
                // The length counts the flags byte, feature index, function and parameters.
                Self::Centurion { device_address } => vec![
                    CENTURION_REPORT_ID,
                    device_address,
                    3 + parameters.len() as u8,
                    0x00,
                ],
            };
            report.extend_from_slice(&[feature_index, HIDPP_SOFTWARE_ID]);
            report.extend_from_slice(parameters);
            report.resize(self.report_length(), 0);
            report
        }

        /// The message from the feature index on, if `bytes` is a complete frame of this kind.
        fn message(self, bytes: &[u8]) -> Option<&[u8]> {
            match (self, bytes) {
                (Self::Centurion { .. }, _) => super::centurion_message(bytes),
                (
                    Self::HidppLong,
                    [
                        HIDPP_LONG_REPORT_ID,
                        HIDPP_DIRECT_DEVICE_INDEX,
                        message @ ..,
                    ],
                ) if bytes.len() == HIDPP_LONG_REPORT_LENGTH => Some(message),
                _ => None,
            }
        }
    }

    struct HidppReader<'a, D> {
        device: &'a mut D,
        profile: HidPresenceProfile,
        framing: Framing,
        state: &'a AtomicU8,
        on_change: &'a Arc<dyn Fn() + Send + Sync>,
        discovered_index: Option<u8>,
    }

    fn parse_hidpp_reply(framing: Framing, bytes: &[u8], feature_index: u8) -> Option<HidppReply> {
        match framing.message(bytes)? {
            [index, HIDPP_SOFTWARE_ID, response @ ..] if *index == feature_index => {
                Some(HidppReply::Response(response.to_vec()))
            }
            [0xff, index, HIDPP_SOFTWARE_ID, code, ..] if *index == feature_index => {
                Some(HidppReply::Error(*code))
            }
            _ => None,
        }
    }

    impl<D: AsyncHidRead + AsyncHidWrite> HidppReader<'_, D> {
        async fn exchange(
            &mut self,
            feature_index: u8,
            parameters: &[u8],
        ) -> anyhow::Result<HidppReply> {
            let request = self.framing.request(feature_index, parameters);
            // The write is timed too: a stalled one would block the query forever.
            // A read abandoned here is picked up by the next one, so no report is lost.
            let reply = async {
                self.device.write_output_report(&request).await?;
                self.read_reply(feature_index).await
            };
            future::or(reply, async {
                Timer::after(REPLY_TIMEOUT).await;
                anyhow::bail!("No reply to feature {feature_index:#04x}")
            })
            .await
        }

        async fn read_reply(&mut self, feature_index: u8) -> anyhow::Result<HidppReply> {
            let mut report = [0; 64];
            loop {
                let count = self.device.read_input_report(&mut report).await?;
                let bytes = &report[..count];
                log::trace!("{}: {bytes:02x?}", self.profile.model);
                if let Some(next) = (self.profile.decode)(bytes, self.discovered_index) {
                    publish(self.profile.model, self.state, next, self.on_change);
                }
                if let Some(reply) = parse_hidpp_reply(self.framing, bytes, feature_index) {
                    return Ok(reply);
                }
            }
        }
    }

    async fn query_initial_state(
        query: InitialQuery,
        reader: &mut HidppReader<'_, impl AsyncHidRead + AsyncHidWrite>,
    ) -> anyhow::Result<HeadsetPresence> {
        match query {
            InitialQuery::HidppAdcMeasurement {
                feature_id,
                unavailable_error,
            } => {
                let feature_index = find_feature(reader, feature_id).await?;
                decode_adc_reply(
                    unavailable_error,
                    reader.exchange(feature_index, &[]).await?,
                )
            }
            InitialQuery::CenturionBridgeConnection { .. } => {
                let bridge_index = find_feature(reader, CENTURION_BRIDGE_FEATURE).await?;
                decode_bridge_reply(reader.exchange(bridge_index, &[]).await?)
            }
        }
    }

    /// Looks the feature up with ROOT.GetFeature and keeps its index for status events.
    async fn find_feature(
        reader: &mut HidppReader<'_, impl AsyncHidRead + AsyncHidWrite>,
        feature_id: u16,
    ) -> anyhow::Result<u8> {
        let feature_index = match reader.exchange(0, &feature_id.to_be_bytes()).await? {
            HidppReply::Response(response) => *response
                .first()
                .ok_or_else(|| anyhow::anyhow!("Empty reply to the feature lookup"))?,
            HidppReply::Error(code) => {
                anyhow::bail!("Feature lookup failed with error {code:#04x}")
            }
        };
        anyhow::ensure!(
            feature_index != 0,
            "Feature {feature_id:#06x} is not exposed"
        );
        reader.discovered_index = Some(feature_index);
        Ok(feature_index)
    }

    /// Bridge function 0 answers `03 e8`, then the same two bytes as its connection event.
    fn decode_bridge_reply(reply: HidppReply) -> anyhow::Result<HeadsetPresence> {
        match reply {
            HidppReply::Response(response) => match response[..] {
                [_, _, high, low, ..] => Ok(super::decode_bridge_connection([high, low])),
                _ => anyhow::bail!("Short Centurion bridge reply: {response:02x?}"),
            },
            HidppReply::Error(code) => {
                anyhow::bail!("Centurion bridge query failed with error {code:#04x}")
            }
        }
    }

    fn decode_adc_reply(
        unavailable_error: u8,
        reply: HidppReply,
    ) -> anyhow::Result<HeadsetPresence> {
        match reply {
            HidppReply::Response(response) => match response[..] {
                [_, _, flags, ..] => Ok(super::decode_adc_flags(flags)),
                _ => anyhow::bail!("Short HID++ ADC measurement reply: {response:02x?}"),
            },
            HidppReply::Error(code) if code == unavailable_error => {
                Ok(HeadsetPresence::Unavailable)
            }
            HidppReply::Error(code) => {
                anyhow::bail!("HID++ ADC measurement failed with error {code:#04x}")
            }
        }
    }

    pub struct HidPresenceMonitor {
        state: Arc<AtomicU8>,
        worker: Option<Task<()>>,
    }

    impl HidPresenceMonitor {
        pub fn start(
            profile: HidPresenceProfile,
            on_change: Arc<dyn Fn() + Send + Sync>,
        ) -> std::io::Result<Self> {
            if !(1..=4096).contains(&profile.report_length) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "HID report length must be 1–4096 bytes",
                ));
            }
            let state = Arc::new(AtomicU8::new(HeadsetPresence::Unknown as u8));
            let (query_done, query_finished) = channel::bounded(1);
            let listen_once = {
                let state = Arc::clone(&state);
                let on_change = Arc::clone(&on_change);
                let query_done = query_done.clone();
                move || {
                    listen(
                        profile,
                        Arc::clone(&state),
                        Arc::clone(&on_change),
                        query_done.clone(),
                    )
                }
            };
            let worker = smol::spawn(supervise(
                profile.model,
                Arc::clone(&state),
                on_change,
                query_done,
                listen_once,
            ));
            // Callers apply the device order right after this, so give the query a chance
            // to answer first rather than routing to a headset that is off.
            if profile.initial_query.is_some() {
                smol::block_on(signal_or_timeout(&query_finished, INITIAL_QUERY_WAIT));
            }
            Ok(Self {
                state,
                worker: Some(worker),
            })
        }

        pub fn presence(&self) -> HeadsetPresence {
            match self.state.load(Ordering::Acquire) {
                1 => HeadsetPresence::Available,
                2 => HeadsetPresence::Unavailable,
                _ => HeadsetPresence::Unknown,
            }
        }
    }

    impl Drop for HidPresenceMonitor {
        fn drop(&mut self) {
            // Cancelling drops a pending read, which closes the device handle.
            if let Some(worker) = self.worker.take() {
                smol::block_on(worker.cancel());
            }
        }
    }

    /// Returns on the first message, when the channel closes, or after `timeout`.
    async fn signal_or_timeout(signal: &Receiver<()>, timeout: Duration) {
        future::or(
            async {
                let _ = signal.recv().await;
            },
            async {
                Timer::after(timeout).await;
            },
        )
        .await;
    }

    /// Runs `listen_once` and retries until the task is cancelled.
    async fn supervise<F: Future<Output = anyhow::Result<()>>>(
        model: &'static str,
        state: Arc<AtomicU8>,
        on_change: Arc<dyn Fn() + Send + Sync>,
        query_done: Sender<()>,
        listen_once: impl Fn() -> F,
    ) {
        let mut last_error = None;
        loop {
            let result = listen_once().await;
            // Don't make the caller wait if listen failed before querying.
            let _ = query_done.try_send(());
            // Losing the provider is not proof that the headset turned off.
            publish(model, &state, HeadsetPresence::Unknown, &on_change);
            if let Err(error) = result
                && is_new_error(&mut last_error, &error)
            {
                log::warn!("{model} presence unavailable: {error}");
            }
            Timer::after(RETRY_DELAY).await;
        }
    }

    fn is_new_error(last_error: &mut Option<String>, error: &anyhow::Error) -> bool {
        let message = error.to_string();
        if last_error.as_ref() == Some(&message) {
            return false;
        }
        *last_error = Some(message);
        true
    }

    fn publish(
        model: &str,
        state: &AtomicU8,
        next: HeadsetPresence,
        on_change: &Arc<dyn Fn() + Send + Sync>,
    ) {
        if state.swap(next as u8, Ordering::AcqRel) != next as u8 {
            log::info!("{model} radio presence: {next:?}");
            on_change();
        }
    }

    async fn open(profile: HidPresenceProfile) -> anyhow::Result<DeviceReaderWriter> {
        let backend = HidBackend::default();
        let mut candidates = backend
            .enumerate()
            .await?
            .filter(|device| {
                profile.matches(
                    device.vendor_id,
                    device.product_id,
                    device.usage_page,
                    device.usage_id,
                )
            })
            .collect::<Vec<_>>()
            .await;
        let candidate = candidates
            .pop()
            .ok_or_else(|| anyhow::anyhow!("{} vendor HID interface not found", profile.model))?;
        anyhow::ensure!(
            candidates.is_empty(),
            "Multiple {} HID interfaces; automatic association is ambiguous",
            profile.model
        );
        Ok(candidate.open().await?)
    }

    async fn listen(
        profile: HidPresenceProfile,
        state: Arc<AtomicU8>,
        on_change: Arc<dyn Fn() + Send + Sync>,
        query_done: Sender<()>,
    ) -> anyhow::Result<()> {
        // The Win32 backend enumerates and opens synchronously.
        let mut device = smol::unblock(move || smol::block_on(open(profile))).await?;
        listen_on(profile, &mut device, &state, &on_change, &query_done).await
    }

    async fn listen_on(
        profile: HidPresenceProfile,
        device: &mut (impl AsyncHidRead + AsyncHidWrite),
        state: &AtomicU8,
        on_change: &Arc<dyn Fn() + Send + Sync>,
        query_done: &Sender<()>,
    ) -> anyhow::Result<()> {
        let mut feature_index = None;
        if let Some(query) = profile.initial_query {
            let mut reader = HidppReader {
                device: &mut *device,
                profile,
                framing: Framing::of(query),
                state,
                on_change,
                discovered_index: None,
            };
            match query_initial_state(query, &mut reader).await {
                Ok(initial_state) => publish(profile.model, state, initial_state, on_change),
                // Status events can't be read without the index, so reconnect and look it up
                // again; Solaar notes that some receivers stay silent until the headset is on.
                Err(error) if reader.discovered_index.is_none() => return Err(error),
                Err(error) => {
                    log::warn!("Cannot query initial {} state: {error:#}", profile.model);
                }
            }
            feature_index = reader.discovered_index;
            let _ = query_done.try_send(());
        }
        log::info!("Listening for {} status events", profile.model);
        // After the status query on connect, monitoring only reads input reports.
        observe_reports(profile, device, state, on_change, feature_index).await
    }

    // Shared by every protocol adapter and exercised with synthetic reports and
    // failures without hardware. Returns only when a read fails.
    async fn observe_reports(
        profile: HidPresenceProfile,
        device: &mut impl AsyncHidRead,
        state: &AtomicU8,
        on_change: &Arc<dyn Fn() + Send + Sync>,
        feature_index: Option<u8>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=4096).contains(&profile.report_length),
            "Invalid HID report length"
        );
        let mut report = vec![0_u8; profile.report_length];
        loop {
            let count = match device.read_input_report(&mut report).await {
                Ok(count) => count,
                Err(error) => {
                    publish(profile.model, state, HeadsetPresence::Unknown, on_change);
                    return Err(error.into());
                }
            };
            let bytes = &report[..count];
            log::trace!("{}: {bytes:02x?}", profile.model);
            if let Some(next) = (profile.decode)(bytes, feature_index) {
                publish(profile.model, state, next, on_change);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::devices::{A50X_PROFILE, G533_PROFILE, PRO_X3_PROFILE};
        use super::*;
        use async_hid::{HidError, HidResult};
        use std::assert_matches;
        use std::collections::VecDeque;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Instant;

        /// Replays scripted reads, then waits forever like an idle device.
        #[derive(Default)]
        struct FakeDevice {
            reads: VecDeque<HidResult<Vec<u8>>>,
            written: Vec<Vec<u8>>,
            stall_writes: bool,
        }

        impl FakeDevice {
            fn replying(reads: impl IntoIterator<Item = HidResult<Vec<u8>>>) -> Self {
                Self {
                    reads: reads.into_iter().collect(),
                    ..Self::default()
                }
            }
        }

        impl AsyncHidRead for FakeDevice {
            async fn read_input_report<'a>(&'a mut self, buf: &'a mut [u8]) -> HidResult<usize> {
                match self.reads.pop_front() {
                    Some(report) => {
                        let report = report?;
                        buf[..report.len()].copy_from_slice(&report);
                        Ok(report.len())
                    }
                    None => future::pending().await,
                }
            }
        }

        impl AsyncHidWrite for FakeDevice {
            async fn write_output_report<'a>(&'a mut self, buf: &'a [u8]) -> HidResult<()> {
                self.written.push(buf.to_vec());
                if self.stall_writes {
                    future::pending::<()>().await;
                }
                Ok(())
            }
        }

        /// A monitor around `listen_once`, so stopping goes through the real `Drop`.
        fn monitor_around<F: Future<Output = anyhow::Result<()>> + Send + 'static>(
            listen_once: impl Fn() -> F + Send + 'static,
        ) -> (HidPresenceMonitor, Receiver<()>) {
            let state = Arc::new(AtomicU8::new(HeadsetPresence::Available as u8));
            let (query_done, query_finished) = channel::bounded(1);
            let worker = smol::spawn(supervise(
                "Synthetic test device",
                Arc::clone(&state),
                Arc::new(|| {}),
                query_done,
                listen_once,
            ));
            let monitor = HidPresenceMonitor {
                state,
                worker: Some(worker),
            };
            (monitor, query_finished)
        }

        #[test]
        fn failed_listen_retries_after_the_delay_until_stopped() {
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let (two_attempts, reached_two) = channel::bounded(1);
            let observed = Arc::clone(&attempts);
            let (monitor, query_finished) = monitor_around(move || {
                let mut attempts = observed.lock().unwrap();
                attempts.push(Instant::now());
                if attempts.len() == 2 {
                    let _ = two_attempts.try_send(());
                }
                future::ready(Err(anyhow::anyhow!("not found")))
            });

            // A failure before the query must not leave the caller waiting.
            smol::block_on(query_finished.recv()).unwrap();
            smol::block_on(reached_two.recv()).unwrap();
            assert_eq!(monitor.presence(), HeadsetPresence::Unknown);

            // Stopping must end the retry wait that follows the second failure.
            let stopping = Instant::now();
            drop(monitor);
            assert!(stopping.elapsed() < RETRY_DELAY);

            let attempts = attempts.lock().unwrap();
            assert_eq!(attempts.len(), 2);
            assert!(attempts[1] - attempts[0] >= RETRY_DELAY);
        }

        #[test]
        fn stopping_drops_a_pending_read_at_once_and_keeps_the_last_state() {
            struct Reading(Arc<AtomicBool>);
            impl Drop for Reading {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }

            let reading = Arc::new(AtomicBool::new(false));
            let (read_started, started) = channel::bounded(1);
            let worker_reading = Arc::clone(&reading);
            let (monitor, _query_finished) = monitor_around(move || {
                let reading = Arc::clone(&worker_reading);
                let read_started = read_started.clone();
                async move {
                    reading.store(true, Ordering::SeqCst);
                    let _guard = Reading(reading);
                    let _ = read_started.try_send(());
                    future::pending().await
                }
            });
            smol::block_on(started.recv()).unwrap();

            let state = Arc::clone(&monitor.state);
            let stopping = Instant::now();
            drop(monitor);

            assert!(stopping.elapsed() < Duration::from_secs(1));
            assert!(!reading.load(Ordering::SeqCst));
            assert_eq!(
                state.load(Ordering::Acquire),
                HeadsetPresence::Available as u8
            );
        }

        #[test]
        fn dropping_a_monitor_ends_its_retry_wait() {
            let profile = HidPresenceProfile {
                vendor_id: 0xffff,
                product_id: 0xffff,
                ..G533_PROFILE
            };
            // The query wait lets the failed attempt finish, so the worker is in its retry wait.
            let monitor = HidPresenceMonitor::start(profile, Arc::new(|| {})).unwrap();
            let stopping = Instant::now();
            drop(monitor);
            assert!(stopping.elapsed() < RETRY_DELAY);
        }

        #[test]
        fn initial_query_wait_ends_on_an_answer_or_the_timeout() {
            let (query_done, query_finished) = channel::bounded(1);
            let long_wait = Duration::from_secs(60);

            let waiting = Instant::now();
            smol::block_on(signal_or_timeout(&query_finished, INITIAL_QUERY_WAIT));
            assert!(waiting.elapsed() >= INITIAL_QUERY_WAIT);

            query_done.try_send(()).unwrap();
            let waiting = Instant::now();
            smol::block_on(signal_or_timeout(&query_finished, long_wait));
            assert!(waiting.elapsed() < long_wait);

            drop(query_done);
            let waiting = Instant::now();
            smol::block_on(signal_or_timeout(&query_finished, long_wait));
            assert!(waiting.elapsed() < long_wait);
        }

        #[test]
        fn repeated_errors_are_reported_once() {
            let mut last_error = None;
            let not_found = anyhow::anyhow!("not found");
            assert!(is_new_error(&mut last_error, &not_found));
            assert!(!is_new_error(&mut last_error, &not_found));
            assert!(is_new_error(&mut last_error, &anyhow::anyhow!("busy")));
            assert!(is_new_error(&mut last_error, &not_found));
        }

        #[test]
        fn invalid_report_lengths_are_rejected_before_starting_a_worker() {
            for report_length in [0, 4097] {
                let profile = HidPresenceProfile {
                    report_length,
                    ..A50X_PROFILE
                };
                assert!(HidPresenceMonitor::start(profile, Arc::new(|| {})).is_err());
            }
        }

        #[test]
        fn duplicate_reports_notify_once_and_provider_failure_resets_to_unknown() {
            let state = AtomicU8::new(HeadsetPresence::Unknown as u8);
            let changes = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&changes);
            let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                observed.fetch_add(1, Ordering::Relaxed);
            });
            let unavailable = vec![2, 12, 4, 0, 19, 0, 5];
            let mut device = FakeDevice::replying([
                Ok(unavailable.clone()),
                Ok(unavailable),
                Err(HidError::Disconnected),
            ]);
            let result = smol::block_on(observe_reports(
                A50X_PROFILE,
                &mut device,
                &state,
                &callback,
                None,
            ));
            assert!(result.is_err());
            assert_eq!(
                state.load(Ordering::Acquire),
                HeadsetPresence::Unknown as u8
            );
            assert_eq!(
                changes.load(Ordering::Relaxed),
                2,
                "duplicate reports do not trigger routing"
            );
        }

        #[test]
        fn another_protocol_can_use_the_same_observer_without_a50x_decoding() {
            fn synthetic_decode(bytes: &[u8], _: Option<u8>) -> Option<HeadsetPresence> {
                match bytes {
                    [0x42, 1] => Some(HeadsetPresence::Available),
                    _ => None,
                }
            }
            let profile = HidPresenceProfile {
                model: "synthetic",
                vendor_id: 1,
                product_id: 2,
                usage_page: 3,
                usage: 4,
                report_length: 8,
                decode: synthetic_decode,
                initial_query: None,
            };
            let available = Arc::new(AtomicBool::new(false));
            let observed = Arc::clone(&available);
            let callback: Arc<dyn Fn() + Send + Sync> =
                Arc::new(move || observed.store(true, Ordering::Relaxed));
            let state = AtomicU8::new(HeadsetPresence::Unknown as u8);
            let mut device = FakeDevice::replying([Ok(vec![0x42, 1])]);
            // The idle device never answers again, so stop once the report is handled.
            smol::block_on(future::or(
                async {
                    observe_reports(profile, &mut device, &state, &callback, None)
                        .await
                        .unwrap();
                },
                async {
                    while !available.load(Ordering::Relaxed) {
                        future::yield_now().await;
                    }
                },
            ));
            assert_eq!(
                state.load(Ordering::Acquire),
                HeadsetPresence::Available as u8
            );
            assert_eq!((A50X_PROFILE.decode)(&[0x42, 1], None), None);
            assert!(profile.matches(1, 2, 3, 4));
            assert!(!profile.matches(1, 2, 3, 5));
        }

        #[test]
        fn hidpp_requests_and_replies_use_the_long_report_format() {
            let framing = Framing::HidppLong;
            let request = framing.request(0, &[0x1f, 0x20]);
            assert_eq!(request.len(), HIDPP_LONG_REPORT_LENGTH);
            assert_eq!(
                &request[..7],
                &[0x11, 0xff, 0, HIDPP_SOFTWARE_ID, 0x1f, 0x20, 0]
            );

            let mut response = [0; HIDPP_LONG_REPORT_LENGTH];
            response[..7].copy_from_slice(&[0x11, 0xff, 7, HIDPP_SOFTWARE_ID, 0x01, 0, 0x01]);
            assert_matches!(
                parse_hidpp_reply(framing, &response, 7),
                Some(HidppReply::Response(parameters)) if parameters[..3] == [0x01, 0, 0x01]
            );

            let mut error = [0; HIDPP_LONG_REPORT_LENGTH];
            error[..6].copy_from_slice(&[0x11, 0xff, 0xff, 7, HIDPP_SOFTWARE_ID, 0x05]);
            assert_matches!(
                parse_hidpp_reply(framing, &error, 7),
                Some(HidppReply::Error(0x05))
            );
            assert!(parse_hidpp_reply(framing, &error[..19], 7).is_none());
            assert!(parse_hidpp_reply(framing, &response, 8).is_none());
        }

        fn centurion_frame(bytes: &[u8]) -> Vec<u8> {
            let mut frame = vec![0; CENTURION_REPORT_LENGTH];
            frame[..bytes.len()].copy_from_slice(bytes);
            frame
        }

        #[test]
        fn centurion_requests_and_replies_match_frames_captured_on_a_pro_x3() {
            let framing = Framing::Centurion {
                device_address: 0x23,
            };
            let lookup = framing.request(0, &[0x00, 0x03]);
            assert_eq!(lookup.len(), CENTURION_REPORT_LENGTH);
            assert_eq!(
                lookup[..8],
                [0x50, 0x23, 0x05, 0x00, 0x00, HIDPP_SOFTWARE_ID, 0x00, 0x03]
            );
            assert!(lookup[8..].iter().all(|&byte| byte == 0));
            assert_eq!(
                framing.request(3, &[])[..6],
                [0x50, 0x23, 0x03, 0x00, 0x03, HIDPP_SOFTWARE_ID]
            );

            // The length byte ends the message; the padding after it is not part of the reply.
            let reply = centurion_frame(&[0x50, 0x23, 0x08, 0x00, 3, 0x0b, 0x03, 0xe8, 0, 1, 1]);
            assert_matches!(
                parse_hidpp_reply(framing, &reply, 3),
                Some(HidppReply::Response(parameters)) if parameters == [0x03, 0xe8, 0, 1, 1]
            );
            let error = centurion_frame(&[0x50, 0x23, 0x05, 0x00, 0xff, 3, 0x0b, 0x04]);
            assert_matches!(
                parse_hidpp_reply(framing, &error, 3),
                Some(HidppReply::Error(0x04))
            );
            // Another client's reply (software ID 7), a fragment, a short read.
            for ignored in [
                centurion_frame(&[0x50, 0x23, 0x08, 0x00, 3, 0x07, 0x03, 0xe8, 0, 1, 1]),
                centurion_frame(&[0x50, 0x23, 0x08, 0x01, 3, 0x0b, 0x03, 0xe8, 0, 1, 1]),
                reply[..20].to_vec(),
            ] {
                assert!(parse_hidpp_reply(framing, &ignored, 3).is_none());
            }
        }

        #[test]
        fn a_short_bridge_reply_fails_the_query_instead_of_reading_padding() {
            let empty = centurion_frame(&[0x50, 0x23, 0x03, 0x00, 3, 0x0b]);
            let reply = parse_hidpp_reply(
                Framing::Centurion {
                    device_address: 0x23,
                },
                &empty,
                3,
            )
            .unwrap();
            assert!(decode_bridge_reply(reply).is_err());
        }

        #[test]
        fn initial_adc_response_and_unavailable_error_set_presence() {
            let mut response = vec![0; 16];
            response[2] = 0x01;
            assert_eq!(
                decode_adc_reply(0x05, HidppReply::Response(response)).unwrap(),
                HeadsetPresence::Available
            );
            assert_eq!(
                decode_adc_reply(0x05, HidppReply::Error(0x05)).unwrap(),
                HeadsetPresence::Unavailable
            );
            assert!(decode_adc_reply(0x05, HidppReply::Error(0x06)).is_err());
        }

        fn hidpp_report(bytes: &[u8]) -> HidResult<Vec<u8>> {
            let mut report = vec![0; HIDPP_LONG_REPORT_LENGTH];
            report[..bytes.len()].copy_from_slice(bytes);
            Ok(report)
        }

        /// Runs the G533 query against canned replies; returns the result,
        /// the written requests and the discovered feature index.
        fn run_query(
            replies: Vec<HidResult<Vec<u8>>>,
        ) -> (anyhow::Result<HeadsetPresence>, Vec<Vec<u8>>, Option<u8>) {
            run_query_on(G533_PROFILE, FakeDevice::replying(replies))
        }

        fn run_query_on(
            profile: HidPresenceProfile,
            mut device: FakeDevice,
        ) -> (anyhow::Result<HeadsetPresence>, Vec<Vec<u8>>, Option<u8>) {
            let state = AtomicU8::new(HeadsetPresence::Unknown as u8);
            let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let query = profile.initial_query.unwrap();
            let mut reader = HidppReader {
                device: &mut device,
                profile,
                framing: Framing::of(query),
                state: &state,
                on_change: &callback,
                discovered_index: None,
            };
            let result = smol::block_on(query_initial_state(query, &mut reader));
            let discovered = reader.discovered_index;
            (result, device.written, discovered)
        }

        #[test]
        fn pro_x3_query_reads_the_bridge_connection_state_captured_in_each_power_state() {
            for (state, expected) in [
                (0x00, HeadsetPresence::Unavailable),
                (0x01, HeadsetPresence::Available),
            ] {
                let (result, written, discovered) = run_query_on(
                    PRO_X3_PROFILE,
                    FakeDevice::replying([
                        // Another client's bridge acknowledgement is not our reply.
                        Ok(centurion_frame(&[0x50, 0x23, 0x03, 0x00, 3, 0x17])),
                        Ok(centurion_frame(&[0x50, 0x23, 0x06, 0x00, 0, 0x0b, 3, 0, 1])),
                        Ok(centurion_frame(&[
                            0x50, 0x23, 0x08, 0x00, 3, 0x0b, 0x03, 0xe8, 0, state, 1,
                        ])),
                    ]),
                );
                assert_eq!(result.unwrap(), expected);
                assert_eq!(discovered, Some(3));
                assert_eq!(
                    written[0][..8],
                    [0x50, 0x23, 0x05, 0x00, 0, 0x0b, 0x00, 0x03]
                );
                assert_eq!(written[1][..6], [0x50, 0x23, 0x03, 0x00, 3, 0x0b]);
            }
        }

        /// Runs `listen_on` until it returns, or for a while past the reply timeout; returns
        /// its result (None while still listening) and the last published state.
        fn run_listen_on(
            profile: HidPresenceProfile,
            mut device: FakeDevice,
        ) -> (Option<anyhow::Result<()>>, u8) {
            let state = AtomicU8::new(HeadsetPresence::Unknown as u8);
            let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let (query_done, _query_finished) = channel::bounded(1);
            let result = smol::block_on(future::or(
                async {
                    Some(listen_on(profile, &mut device, &state, &callback, &query_done).await)
                },
                async {
                    Timer::after(REPLY_TIMEOUT + Duration::from_millis(500)).await;
                    None
                },
            ));
            (result, state.into_inner())
        }

        #[test]
        fn a_silent_receiver_ends_listening_so_the_lookup_is_retried() {
            let (result, _) = run_listen_on(PRO_X3_PROFILE, FakeDevice::default());
            assert!(result.unwrap().is_err());
        }

        #[test]
        fn a_failed_status_read_after_the_lookup_keeps_listening_for_events() {
            let (result, state) = run_listen_on(
                PRO_X3_PROFILE,
                FakeDevice::replying([
                    Ok(centurion_frame(&[0x50, 0x23, 0x06, 0x00, 0, 0x0b, 3, 0, 1])),
                    Ok(centurion_frame(&[
                        0x50, 0x23, 0x05, 0x00, 0xff, 3, 0x0b, 0x04,
                    ])),
                    Ok(centurion_frame(&[
                        0x50, 0x23, 0x05, 0x00, 3, 0x00, 0x00, 0x01,
                    ])),
                ]),
            );
            assert!(result.is_none());
            assert_eq!(state, HeadsetPresence::Available as u8);
        }

        #[test]
        fn query_looks_up_the_feature_then_reads_status_at_the_discovered_index() {
            let (result, written, discovered) = run_query(vec![
                hidpp_report(&[0x11, 0xff, 0, HIDPP_SOFTWARE_ID, 9]),
                hidpp_report(&[0x11, 0xff, 9, HIDPP_SOFTWARE_ID, 0x0f, 0x14, 0x01]),
            ]);
            assert_eq!(result.unwrap(), HeadsetPresence::Available);
            assert_eq!(discovered, Some(9));
            assert_eq!(
                written[0][..7],
                [0x11, 0xff, 0, HIDPP_SOFTWARE_ID, 0x1f, 0x20, 0]
            );
            assert_eq!(written[1][..4], [0x11, 0xff, 9, HIDPP_SOFTWARE_ID]);
        }

        #[test]
        fn query_maps_the_configured_error_to_unavailable_but_keeps_the_index() {
            let (result, _, discovered) = run_query(vec![
                hidpp_report(&[0x11, 0xff, 0, HIDPP_SOFTWARE_ID, 9]),
                hidpp_report(&[0x11, 0xff, 0xff, 9, HIDPP_SOFTWARE_ID, 0x05]),
            ]);
            assert_eq!(result.unwrap(), HeadsetPresence::Unavailable);
            assert_eq!(discovered, Some(9));
        }

        #[test]
        fn query_gives_up_when_no_reply_arrives() {
            let waiting = Instant::now();
            let (result, written, discovered) = run_query(Vec::new());
            assert!(result.is_err());
            assert!(waiting.elapsed() >= REPLY_TIMEOUT);
            assert_eq!(written.len(), 1);
            assert_eq!(discovered, None);
        }

        #[test]
        fn query_gives_up_when_the_request_write_stalls() {
            // Fails rather than hangs if the write ever escapes the timeout again.
            let (result, written, _) = smol::block_on(future::or(
                smol::unblock(|| {
                    run_query_on(
                        G533_PROFILE,
                        FakeDevice {
                            stall_writes: true,
                            ..FakeDevice::default()
                        },
                    )
                }),
                async {
                    Timer::after(REPLY_TIMEOUT * 3).await;
                    panic!("a stalled write blocked the query")
                },
            ));
            assert!(result.is_err());
            assert_eq!(written.len(), 1);
        }
    }
}

pub use windows::HidPresenceMonitor;
