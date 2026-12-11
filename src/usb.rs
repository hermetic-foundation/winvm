use std::fmt::{self, Display, Formatter};
use std::process::Command;
use std::str::FromStr;

#[derive(Clone, Copy)]
pub struct UsbDevice {
    bus: u8,
    address: u8,
}

impl FromStr for UsbDevice {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "expected BUS/DEVICE from lsusb (bus 1-255, device 1-127)";
        let (bus, address) = value.split_once('/').ok_or(INVALID)?;
        let bus = decimal_byte(bus).filter(|&bus| bus > 0).ok_or(INVALID)?;
        let address = decimal_byte(address)
            .filter(|address| (1..=127).contains(address))
            .ok_or(INVALID)?;
        Ok(Self { bus, address })
    }
}

fn decimal_byte(value: &str) -> Option<u8> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

impl Display for UsbDevice {
    fn fmt(&self, format: &mut Formatter<'_>) -> fmt::Result {
        write!(format, "{:03}/{:03}", self.bus, self.address)
    }
}

pub fn append_cli_args(command: &mut Command, devices: &[UsbDevice]) {
    for device in devices {
        command.arg("--usb").arg(device.to_string());
    }
}

pub fn append_qemu_args(command: &mut Command, devices: &[UsbDevice]) {
    if devices.is_empty() {
        return;
    }
    command.args(["-device", "qemu-xhci,id=winvm-usb"]);
    for device in devices {
        command.arg("-device").arg(format!(
            "usb-host,bus=winvm-usb.0,hostbus={},hostaddr={}",
            device.bus, device.address
        ));
    }
}
