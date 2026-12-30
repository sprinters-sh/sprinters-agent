//! Gives the agent an address of its own on the loopback interface. Unlike `localhost`, containers can reach it too, through
//! their gateway, which is the VM.

use crate::error::{Context, Error, Result};
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketType, recv, send, socket};
use std::net::Ipv4Addr;

const RTM_NEWADDR: u16 = 20;
const NLMSG_ERROR: u16 = 2;
/// Request, answer when done, create.
const FLAGS: u16 = 0x1 | 0x4 | 0x400;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const EEXIST: i32 = 17;

pub fn add(address: Ipv4Addr) -> Result<()> {
    let what = || format!("adding the address {address}");
    let index = std::fs::read_to_string("/sys/class/net/lo/ifindex").context(what)?;
    let index: u32 = index.trim().parse().context(what)?;
    // Without a protocol, this is NETLINK_ROUTE
    let socket = socket(AddressFamily::NETLINK, SocketType::RAW, None).context(what)?;
    send(&socket, &message(address, index), SendFlags::empty()).context(what)?;

    let mut answer = [0; 1024];
    let (_, length) = recv(&socket, &mut answer, RecvFlags::empty()).context(what)?;
    match error(&answer[..length.min(1024)]) {
        Some(0 | EEXIST) => Ok(()),
        Some(e) => Err(std::io::Error::from_raw_os_error(e)).context(what),
        None => Err(Error::new("unexpected answer of the kernel")).context(what),
    }
}

fn message(address: Ipv4Addr, index: u32) -> Vec<u8> {
    // Address family, prefix length, flags, scope (this host only), interface
    let mut body = vec![2, 32, 0, 254];
    body.extend(index.to_ne_bytes());
    for kind in [IFA_LOCAL, IFA_ADDRESS] {
        body.extend(8_u16.to_ne_bytes());
        body.extend(kind.to_ne_bytes());
        body.extend(address.octets());
    }
    let mut message = Vec::new();
    message.extend(u32::try_from(16 + body.len()).unwrap_or_default().to_ne_bytes());
    message.extend(RTM_NEWADDR.to_ne_bytes());
    message.extend(FLAGS.to_ne_bytes());
    // Sequence number and sender
    message.extend([0; 8]);
    message.extend(body);
    message
}

/// The error number of the answer, 0 for success.
fn error(answer: &[u8]) -> Option<i32> {
    let kind = u16::from_ne_bytes(answer.get(4..6)?.try_into().ok()?);
    let code = i32::from_ne_bytes(answer.get(16..20)?.try_into().ok()?);
    (kind == NLMSG_ERROR).then_some(-code)
}
