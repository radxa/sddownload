//! USB matching deliberately uses raw iConfiguration (0=ROM, 4=fastboot),
//! not bConfigurationValue. All protocol I/O is injectable for peer tests.
use anyhow::{bail, ensure, Context as _, Result};
use rusb::{
    Context, Device, DeviceHandle, Direction, Hotplug, HotplugBuilder, TransferType, UsbContext,
};
use std::{
    io::Read,
    path::Path,
    thread,
    time::{Duration, Instant},
};

pub trait BulkTransport {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize>;
    fn write(&mut self, buffer: &[u8]) -> Result<usize>;
}

pub fn write_all(transport: &mut impl BulkTransport, bytes: &[u8]) -> Result<()> {
    write_all_with_progress(transport, bytes, |_| {})
}

pub(crate) fn write_all_with_progress(
    transport: &mut impl BulkTransport,
    mut bytes: &[u8],
    mut progress: impl FnMut(u64),
) -> Result<()> {
    while !bytes.is_empty() {
        let n = transport.write(&bytes[..bytes.len().min(0x4000)])?;

        ensure!(
            n > 0 && n <= bytes.len().min(0x4000),
            "USB write made invalid progress"
        );
        bytes = &bytes[n..];
        progress(n as u64);
    }

    Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Rom,
    Fastboot,
}

impl Mode {
    pub fn from_configuration_index(index: u8) -> Option<Self> {
        match index {
            0 => Some(Self::Rom),
            4 => Some(Self::Fastboot),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct DeviceInfo {
    pub device: Device<Context>,
    pub configuration: u8,
    pub interface: u8,
    pub alternate: u8,
    pub input: u8,
    pub output: u8,
    pub configuration_index: u8,
    pub serial: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Port(u8, Vec<u8>);

impl std::fmt::Display for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        for port in &self.1 {
            write!(f, ".{port}")?;
        }
        Ok(())
    }
}

impl DeviceInfo {
    pub fn port(&self) -> Result<Port> {
        port(&self.device)
    }

    pub fn address(&self) -> u8 {
        self.device.address()
    }

    pub fn bus(&self) -> u8 {
        self.device.bus_number()
    }

    pub fn wait_ready(mut self, timeout: Duration) -> Result<Self> {
        wait_for_match(timeout, "USB permissions", || {
            match read_serial(&self.device) {
                Ok(serial) => {
                    self.serial = serial;
                    Ok(vec![self.clone()])
                }
                Err(error) if error.downcast_ref::<rusb::Error>() == Some(&rusb::Error::Access) => {
                    Err(TransientDiscovery(format!("{error:#}")).into())
                }
                Err(error) => Err(error),
            }
        })
    }
}

fn port(device: &Device<Context>) -> Result<Port> {
    let ports = device.port_numbers().context("read USB port path")?;
    ensure!(!ports.is_empty(), "missing USB port path");
    Ok(Port(device.bus_number(), ports))
}

fn supported_download_id(vendor: u16, product: u16) -> bool {
    vendor == 0x3273 && (1..=5).contains(&product)
}

fn inspect(
    device: &Device<Context>,
    protocol: u8,
    accepts_configuration: impl Fn(u8) -> bool,
) -> Option<DeviceInfo> {
    let descriptor = device.device_descriptor().ok()?;
    if protocol == 3 && !supported_download_id(descriptor.vendor_id(), descriptor.product_id()) {
        return None;
    }
    for index in 0..descriptor.num_configurations() {
        let Ok(config) = device.config_descriptor(index) else {
            continue;
        };
        let configuration_index = config.description_string_index().unwrap_or(0);
        if !accepts_configuration(configuration_index) {
            continue;
        }
        for interface in config.interfaces() {
            for alt in interface.descriptors() {
                if (alt.class_code(), alt.sub_class_code(), alt.protocol_code())
                    != (0xff, 0x42, protocol)
                {
                    continue;
                }
                let mut input = None;
                let mut output = None;
                for endpoint in alt.endpoint_descriptors() {
                    if endpoint.transfer_type() == TransferType::Bulk {
                        match endpoint.direction() {
                            Direction::In => input = Some(endpoint.address()),
                            Direction::Out => output = Some(endpoint.address()),
                        }
                    }
                }
                if let (Some(input), Some(output)) = (input, output) {
                    return Some(DeviceInfo {
                        device: device.clone(),
                        configuration: config.number(),
                        interface: alt.interface_number(),
                        alternate: alt.setting_number(),
                        input,
                        output,
                        configuration_index,
                        serial: String::new(),
                    });
                }
            }
        }
    }
    None
}

fn read_serial(device: &Device<Context>) -> Result<String> {
    let descriptor = device.device_descriptor()?;
    let hint = |operation, error| {
        let permissions = if error == rusb::Error::Access {
            " (check udev/device permissions)"
        } else {
            ""
        };
        format!(
            "USB {:04x}:{:04x}: {operation}{permissions}",
            descriptor.vendor_id(),
            descriptor.product_id()
        )
    };
    let handle = device
        .open()
        .map_err(|error| anyhow::Error::new(error).context(hint("open", error)))?;
    if descriptor.serial_number_string_index().is_some() {
        return handle
            .read_serial_number_string_ascii(&descriptor)
            .map_err(|error| anyhow::Error::new(error).context(hint("read serial", error)));
    }
    Ok(String::new())
}

fn transient(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<rusb::Error>(),
        Some(rusb::Error::Access | rusb::Error::NoDevice)
    )
}

pub fn discover(protocol: u8, serial: &str) -> Result<Vec<DeviceInfo>> {
    discover_matching(protocol, serial, None, |_| true)
}

#[derive(Debug)]
struct TransientDiscovery(String);

impl std::fmt::Display for TransientDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TransientDiscovery {}

fn discover_matching(
    protocol: u8,
    serial: &str,
    location: Option<&Port>,
    accepts_configuration: impl Fn(u8) -> bool,
) -> Result<Vec<DeviceInfo>> {
    let context = Context::new().context("initialize libusb")?;
    let mut matches = vec![];
    let mut failures = vec![];

    for device in context.devices()?.iter() {
        if location.is_some_and(|expected| port(&device).as_ref().ok() != Some(expected)) {
            continue;
        }
        let Some(mut info) = inspect(&device, protocol, &accepts_configuration) else {
            continue;
        };
        match read_serial(&device) {
            Ok(found) if serial.is_empty() || found == serial => {
                info.serial = found;
                matches.push(info);
            }
            Ok(_) => {}
            Err(error) => failures.push(error),
        }
    }

    if matches.is_empty() && !failures.is_empty() {
        let retryable = failures.iter().all(transient);
        let message = failures
            .into_iter()
            .map(|error| format!("{error:#}"))
            .collect::<Vec<_>>()
            .join("; ");
        if retryable {
            return Err(TransientDiscovery(message).into());
        }
        bail!("{message}");
    }

    Ok(matches)
}

pub fn wait_for(protocol: u8, serial: &str, timeout: Duration) -> Result<DeviceInfo> {
    wait_for_match(timeout, "USB device", || {
        discover_matching(protocol, serial, None, |index| {
            protocol != 3 || Mode::from_configuration_index(index).is_some()
        })
    })
}

pub fn wait_for_mode(serial: &str, timeout: Duration, mode: Mode) -> Result<DeviceInfo> {
    wait_for_match(timeout, &format!("{mode:?} device"), || {
        discover_matching(3, serial, None, |index| {
            Mode::from_configuration_index(index) == Some(mode)
        })
    })
}

pub fn wait_on_port(port: &Port, timeout: Duration, mode: Option<Mode>) -> Result<DeviceInfo> {
    wait_for_match(timeout, &format!("download device on USB port {port}"), || {
        discover_matching(3, "", Some(port), |index| {
            Mode::from_configuration_index(index)
                .is_some_and(|found| mode.is_none_or(|wanted| found == wanted))
        })
    })
}

pub enum HotplugEvent {
    Arrived { info: DeviceInfo, adb: bool },
    Left { bus: u8, address: u8 },
}

struct Monitor<F> {
    notify: F,
    include_adb: bool,
}

impl<F: FnMut(HotplugEvent) + Send> Hotplug<Context> for Monitor<F> {
    fn device_arrived(&mut self, device: Device<Context>) {
        if let Some(info) = inspect(&device, 3, |index| {
            Mode::from_configuration_index(index).is_some()
        }) {
            (self.notify)(HotplugEvent::Arrived { info, adb: false });
        } else if self.include_adb && device.device_descriptor().is_ok_and(|d| {
            supported_download_id(d.vendor_id(), d.product_id())
                || (d.vendor_id(), d.product_id()) == (0x18d1, 0x4d00)
        }) {
            if let Some(info) = inspect(&device, 1, |_| true) {
                (self.notify)(HotplugEvent::Arrived { info, adb: true });
            }
        }
    }

    fn device_left(&mut self, device: Device<Context>) {
        (self.notify)(HotplugEvent::Left {
            bus: device.bus_number(),
            address: device.address(),
        });
    }
}

pub fn monitor_downloads(
    include_adb: bool,
    notify: impl FnMut(HotplugEvent) + Send + 'static,
) -> Result<()> {
    ensure!(rusb::has_hotplug(), "parallel daemon mode requires libusb hotplug support");
    let context = Context::new().context("initialize USB hotplug")?;
    let _registration = HotplugBuilder::new()
        .enumerate(true)
        .register(
            &context,
            Box::new(Monitor {
                notify,
                include_adb,
            }),
        )
        .context("register USB hotplug listener")?;
    loop {
        match context.handle_events(None) {
            Ok(()) | Err(rusb::Error::Interrupted) => {}
            Err(error) => return Err(error).context("monitor USB hotplug"),
        }
    }
}

fn wait_for_match<T>(
    timeout: Duration,
    description: &str,
    mut scan: impl FnMut() -> Result<Vec<T>>,
) -> Result<T> {
    let start = Instant::now();
    let mut last_failure = None;

    loop {
        match scan() {
            Ok(mut matches) => {
                ensure!(
                    matches.len() <= 1,
                    "multiple compatible USB devices; select one with --sn"
                );
                if let Some(info) = matches.pop() {
                    return Ok(info);
                }
            }
            Err(error) if error.is::<TransientDiscovery>() => {
                // Linux can expose the node before udev sets its permissions.
                if last_failure.is_none() {
                    crate::statusln!("Waiting for {description} ({error})");
                }
                last_failure = Some(error);
            }
            Err(error) => return Err(error),
        }

        let interval = Duration::from_millis(50);
        let delay = if timeout.is_zero() {
            interval
        } else {
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                let message = format!("timed out waiting for {description}");
                return match last_failure {
                    Some(error) => Err(error.context(message)),
                    None => Err(anyhow::anyhow!(message)),
                };
            }
            interval.min(left)
        };
        thread::sleep(delay);
    }
}

/// The timeout limits silence between successful USB transfers, not the total
/// duration of a connection, command, or image. Zero keeps libusb's unlimited
/// timeout convention. Explicit clock values keep the policy testable without
/// hardware or sleeps.
struct IdleTimeout {
    timeout: Duration,
    deadline: Option<Instant>,
}

impl IdleTimeout {
    fn new(timeout: Duration, now: Instant) -> Result<Self> {
        let mut idle = Self {
            timeout,
            deadline: None,
        };
        idle.reset(now)?;
        Ok(idle)
    }

    fn reset(&mut self, now: Instant) -> Result<()> {
        self.deadline = if self.timeout.is_zero() {
            None
        } else {
            Some(
                now.checked_add(self.timeout)
                    .context("USB timeout exceeds clock range")?,
            )
        };
        Ok(())
    }

    fn remaining(&self, now: Instant) -> Result<Duration> {
        match self.deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(now);
                if remaining.is_zero() {
                    return Err(anyhow::Error::new(rusb::Error::Timeout).context(format!(
                        "USB transfer inactivity timeout ({:?} without progress)",
                        self.timeout
                    )));
                }
                Ok(remaining)
            }
            None => Ok(Duration::ZERO),
        }
    }

    fn transfer(
        &mut self,
        mut clock: impl FnMut() -> Instant,
        operation: impl FnOnce(Duration) -> rusb::Result<usize>,
    ) -> Result<usize> {
        let count = operation(self.remaining(clock())?)?;
        if count > 0 {
            self.reset(clock())?;
        }
        Ok(count)
    }
}

pub struct UsbLink {
    handle: DeviceHandle<Context>,
    interface: u8,
    input: u8,
    output: u8,
    idle: IdleTimeout,
}

impl UsbLink {
    pub fn open(info: DeviceInfo, timeout: Duration) -> Result<Self> {
        let handle = info.device.open()?;

        if handle.active_configuration().ok() != Some(info.configuration) {
            handle.set_active_configuration(info.configuration)?;
        }

        match handle.set_auto_detach_kernel_driver(true) {
            Ok(()) | Err(rusb::Error::NotSupported) => {}

            Err(e) => return Err(e.into()),
        }
        handle
            .claim_interface(info.interface)
            .context("claim USB interface (another downloader/ADB server may own it)")?;

        if info.alternate != 0 {
            handle.set_alternate_setting(info.interface, info.alternate)?;
        }

        Ok(Self {
            handle,
            interface: info.interface,
            input: info.input,
            output: info.output,
            idle: IdleTimeout::new(timeout, Instant::now())?,
        })
    }

    pub fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.idle = IdleTimeout::new(timeout, Instant::now())?;
        Ok(())
    }
}

impl BulkTransport for UsbLink {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let n = buffer.len().min(0x4000);

        if n == 0 {
            return Ok(0);
        }

        let count = self
            .idle
            .transfer(Instant::now, |timeout| {
                self.handle.read_bulk(self.input, &mut buffer[..n], timeout)
            })
            .with_context(|| format!("USB bulk read (inactivity limit {:?})", self.idle.timeout))?;

        ensure!(count > 0, "USB disconnected/empty read");

        Ok(count)
    }

    fn write(&mut self, buffer: &[u8]) -> Result<usize> {
        let n = buffer.len().min(0x4000);
        if n == 0 {
            return Ok(0);
        }
        let count = self
            .idle
            .transfer(Instant::now, |timeout| {
                self.handle.write_bulk(self.output, &buffer[..n], timeout)
            })
            .with_context(|| {
                format!("USB bulk write (inactivity limit {:?})", self.idle.timeout)
            })?;
        ensure!(count > 0, "USB bulk write made no progress");
        Ok(count)
    }
}

impl Drop for UsbLink {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(self.interface);
    }
}

/// SemiDrive ROM easyboot is a raw file stream; it is not a subprocess or
/// a fastboot download command. This client works with any bulk transport.
pub struct EasybootClient<T: BulkTransport> {
    pub transport: T,
}

impl<T: BulkTransport> EasybootClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn download(&mut self, path: impl AsRef<Path>) -> Result<u64> {
        let mut file = std::fs::File::open(path)?;

        let size = file.metadata()?.len();

        self.download_reader(&mut file, size)
    }

    pub fn download_reader<R: Read + ?Sized>(&mut self, source: &mut R, size: u64) -> Result<u64> {
        ensure!(size > 0, "ROM loader is empty");

        let mut buffer = vec![0; 0x4000];
        let mut remaining = size;

        while remaining != 0 {
            let count = remaining.min(buffer.len() as u64) as usize;

            source
                .read_exact(&mut buffer[..count])
                .context("ROM loader was truncated")?;
            write_all(&mut self.transport, &buffer[..count])?;

            remaining -= count as u64;
        }

        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn only_known_semidrive_ids_are_download_candidates() {
        assert!(supported_download_id(0x3273, 0x0004));
        assert!(!supported_download_id(0x3273, 0xffff));
        assert!(!supported_download_id(0x18d1, 0x4d00));
        assert!(!supported_download_id(0x18d1, 0x0004));
    }

    #[test]
    fn discovery_waits_for_usb_node_permissions_after_hotplug() {
        let mut scans = [
            Ok(vec![]),
            Err(TransientDiscovery("USB 3273:0004: Access denied".into()).into()),
            Ok(vec!["ready"]),
        ]
        .into_iter();
        assert_eq!(
            wait_for_match(Duration::ZERO, "USB device", || scans.next().unwrap()).unwrap(),
            "ready"
        );
    }

    #[test]
    fn discovery_timeout_preserves_permission_diagnostic() {
        let error = wait_for_match::<()>(Duration::from_millis(1), "Fastboot device", || {
            Err(TransientDiscovery("USB 3273:0004: Access denied".into()).into())
        })
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "timed out waiting for Fastboot device: USB 3273:0004: Access denied"
        );
    }

    #[test]
    fn discovery_still_reports_multiple_devices_and_nontransient_errors() {
        for (scan, expected) in [
            (Ok(vec![(), ()]), "multiple compatible USB devices"),
            (Err(anyhow::anyhow!("initialize libusb")), "initialize libusb"),
        ] {
            let mut scan = Some(scan);
            let error = wait_for_match(Duration::ZERO, "USB device", || scan.take().unwrap())
                .unwrap_err();
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    fn active_full_partial_and_response_transfers_can_exceed_total_timeout() {
        let start = Instant::now();
        let now = Cell::new(start);
        let limit = Duration::from_secs(400);
        let mut idle = IdleTimeout::new(limit, start).unwrap();
        for index in 0..1000 {
            let count = [0x4000, 1, 64][index % 3];
            assert_eq!(
                idle.transfer(
                    || now.get(),
                    |timeout| {
                        assert_eq!(timeout, limit);
                        now.set(now.get() + Duration::from_secs(1));
                        Ok(count)
                    }
                )
                .unwrap(),
                count
            );
        }
        assert!(now.get().duration_since(start) > limit);
        assert_eq!(idle.remaining(now.get()).unwrap(), limit);
    }

    #[test]
    fn stalled_transfer_uses_remaining_idle_budget_and_does_not_renew_it() {
        let start = Instant::now();
        let now = Cell::new(start + Duration::from_secs(2));
        let mut idle = IdleTimeout::new(Duration::from_secs(5), start).unwrap();
        let error = idle
            .transfer(
                || now.get(),
                |timeout| {
                    assert_eq!(timeout, Duration::from_secs(3));
                    now.set(start + Duration::from_secs(5));
                    Err(rusb::Error::Timeout)
                },
            )
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<rusb::Error>(),
            Some(&rusb::Error::Timeout)
        );
        let called = Cell::new(false);
        let error = idle
            .transfer(
                || now.get(),
                |_| {
                    called.set(true);
                    Ok(1)
                },
            )
            .unwrap_err();
        assert!(!called.get());
        assert!(error.to_string().contains("inactivity timeout"));
        assert_eq!(
            error.downcast_ref::<rusb::Error>(),
            Some(&rusb::Error::Timeout)
        );
    }

    #[test]
    fn zero_length_result_does_not_count_as_transfer_progress() {
        let start = Instant::now();
        let mut idle = IdleTimeout::new(Duration::from_secs(5), start).unwrap();
        let almost_expired = start + Duration::from_secs(4);
        assert_eq!(idle.transfer(|| almost_expired, |_| Ok(0)).unwrap(), 0);
        assert_eq!(
            idle.remaining(almost_expired).unwrap(),
            Duration::from_secs(1)
        );
        assert!(idle.remaining(start + Duration::from_secs(5)).is_err());
    }

    #[test]
    fn progress_renews_timeout_from_transfer_completion() {
        let start = Instant::now();
        let now = Cell::new(start + Duration::from_secs(4));
        let mut idle = IdleTimeout::new(Duration::from_secs(5), start).unwrap();
        idle.transfer(
            || now.get(),
            |timeout| {
                assert_eq!(timeout, Duration::from_secs(1));
                now.set(start + Duration::from_secs(5));
                Ok(1)
            },
        )
        .unwrap();
        assert_eq!(idle.remaining(now.get()).unwrap(), Duration::from_secs(5));
        assert_eq!(
            idle.remaining(start + Duration::from_secs(9)).unwrap(),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn zero_timeout_remains_unlimited_and_unrepresentable_values_are_rejected() {
        let start = Instant::now();
        let later = start + Duration::from_secs(1_000_000);
        let mut idle = IdleTimeout::new(Duration::ZERO, start).unwrap();
        idle.transfer(
            || later,
            |timeout| {
                assert_eq!(timeout, Duration::ZERO);
                Ok(64)
            },
        )
        .unwrap();
        assert_eq!(idle.remaining(later).unwrap(), Duration::ZERO);
        assert!(IdleTimeout::new(Duration::MAX, start).is_err());
    }

    struct Peer(Vec<u8>);
    impl BulkTransport for Peer {
        fn read(&mut self, _: &mut [u8]) -> Result<usize> {
            bail!("unexpected ROM read")
        }

        fn write(&mut self, b: &[u8]) -> Result<usize> {
            let n = b.len().min(37);
            self.0.extend_from_slice(&b[..n]);

            Ok(n)
        }
    }

    #[test]
    fn rom_is_unframed_and_handles_partial_writes() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let data = vec![0x42; 40000];
        std::fs::write(f.path(), &data).unwrap();
        let mut client = EasybootClient::new(Peer(vec![]));
        assert_eq!(client.download(f.path()).unwrap(), 40000);
        assert_eq!(client.transport.0, data);
    }

    #[test]
    fn modes_use_string_index() {
        assert_eq!(Mode::from_configuration_index(0), Some(Mode::Rom));
        assert_eq!(Mode::from_configuration_index(4), Some(Mode::Fastboot));
        assert_eq!(Mode::from_configuration_index(1), None);
    }
}
