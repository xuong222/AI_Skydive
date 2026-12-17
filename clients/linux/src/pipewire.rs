//! PipeWire native messages and a raw video buffer.
//!
//! The ScreenCast portal hands back a socket. The first things said on it are
//! Hello, GetRegistry and Sync: a 16-byte header (protocol version 3) and a
//! SPA pod payload. A registry global names the stream node. The pixels
//! themselves are a raw video buffer; [`decode_video`] turns BGRx, BGRA and
//! the other packed formats a compositor offers into the BGRA [`Picture`]
//! capture already turns into a JPEG. Tests feed the bytes. The socket is
//! opened only on Linux, and only after the portal has returned a descriptor.

use crate::capture::{Picture, MAX_SIDE};

/// Protocol-native header is 16 bytes from version 3.
const HEADER_LEN: usize = 16;
/// `PW_CORE_METHOD_HELLO`.
const OP_HELLO: u32 = 1;
/// `PW_CORE_METHOD_SYNC`.
const OP_SYNC: u32 = 2;
/// `PW_CORE_METHOD_GET_REGISTRY`.
const OP_GET_REGISTRY: u32 = 5;
/// `PW_CORE_EVENT_DONE`.
const OP_DONE: u32 = 1;
/// `PW_REGISTRY_EVENT_GLOBAL`.
const OP_GLOBAL: u32 = 0;
/// `PW_VERSION_CORE`, the integer Hello carries.
const CORE_VERSION: i32 = 4;
/// Registry interface version asked of the server.
const REGISTRY_VERSION: i32 = 3;
/// `SPA_ASYNC_BIT`. Sync's sequence is this bit plus the message sequence.
const ASYNC_BIT: u32 = 1 << 30;

const SPA_BOOL: u32 = 2;
const SPA_ID: u32 = 3;
const SPA_INT: u32 = 4;
const SPA_STRING: u32 = 8;
const SPA_STRUCT: u32 = 14;

/// `enum spa_video_format`, the values a screencast buffer uses.
pub(crate) const FORMAT_RGBX: u32 = 7;
pub(crate) const FORMAT_BGRX: u32 = 8;
pub(crate) const FORMAT_XRGB: u32 = 9;
pub(crate) const FORMAT_XBGR: u32 = 10;
pub const FORMAT_RGBA: u32 = 11;
pub const FORMAT_BGRA: u32 = 12;
pub const FORMAT_ARGB: u32 = 13;
pub const FORMAT_ABGR: u32 = 14;
pub const FORMAT_RGB: u32 = 15;
pub const FORMAT_BGR: u32 = 16;

/// One native message. `fds` is how many descriptors follow out of band;
/// the bytes themselves are `payload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: u32,
    pub opcode: u32,
    pub seq: u32,
    pub fds: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Global {
    pub id: u32,
    pub permissions: u32,
    pub type_name: String,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pod {
    type_: u32,
    body: Vec<u8>,
}

fn fail(text: &str) -> String {
    format!("pipewire: {text}")
}

fn align(len: usize) -> usize {
    (len + 7) & !7
}

fn pod(type_: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + align(body.len()));
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&type_.to_le_bytes());
    out.extend_from_slice(body);
    out.resize(align(out.len()), 0);
    out
}

fn pod_int(value: i32) -> Vec<u8> {
    pod(SPA_INT, &value.to_le_bytes())
}

#[cfg_attr(not(test), allow(dead_code))]
fn pod_string(text: &str) -> Vec<u8> {
    let mut body = text.as_bytes().to_vec();
    body.push(0);
    pod(SPA_STRING, &body)
}

fn pod_struct(children: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for child in children {
        body.extend_from_slice(child);
    }
    pod(SPA_STRUCT, &body)
}

/// Header then payload. Opcode lives in the top byte of the second word and
/// the payload length in the low 24 bits, which is what a version-3 peer reads.
pub fn encode(message: &Message) -> Result<Vec<u8>, String> {
    let size = u32::try_from(message.payload.len()).map_err(|_| fail("the message is too large"))?;
    if size > 0x00ff_ffff || message.opcode > 0xff {
        return Err(fail("the message does not fit a version-3 header"));
    }
    let mut out = Vec::with_capacity(HEADER_LEN + message.payload.len());
    out.extend_from_slice(&message.id.to_le_bytes());
    out.extend_from_slice(&(message.opcode << 24 | size).to_le_bytes());
    out.extend_from_slice(&message.seq.to_le_bytes());
    out.extend_from_slice(&message.fds.to_le_bytes());
    out.extend_from_slice(&message.payload);
    Ok(out)
}

pub fn decode(bytes: &[u8]) -> Result<(Message, usize), String> {
    if bytes.len() < HEADER_LEN {
        return Err(fail("the header is short"));
    }
    let id = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let word = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let seq = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let fds = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let opcode = word >> 24;
    let size = (word & 0x00ff_ffff) as usize;
    let total = HEADER_LEN + size;
    if bytes.len() < total {
        return Err(fail("the message is short"));
    }
    Ok((
        Message { id, opcode, seq, fds, payload: bytes[HEADER_LEN..total].to_vec() },
        total,
    ))
}

fn take_pod(data: &[u8]) -> Result<(Pod, usize), String> {
    if data.len() < 8 {
        return Err(fail("a pod is short"));
    }
    let size = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    let type_ = u32::from_le_bytes(data[4..8].try_into().unwrap());
    let end = 8 + size;
    if data.len() < end {
        return Err(fail("a pod is short"));
    }
    if data.len() < align(end) && data.len() != end {
        return Err(fail("a pod is short"));
    }
    let consumed = if data.len() >= align(end) { align(end) } else { end };
    Ok((Pod { type_, body: data[8..end].to_vec() }, consumed))
}

fn parse_struct(payload: &[u8]) -> Result<Vec<Pod>, String> {
    let (pod, _) = take_pod(payload)?;
    if pod.type_ != SPA_STRUCT {
        return Err(fail("the payload is not a struct"));
    }
    let mut rest = pod.body.as_slice();
    let mut out = Vec::new();
    while !rest.is_empty() {
        // Padding at the end of a struct is not another pod. A pod header
        // that is only zeros is that padding.
        if rest.iter().all(|byte| *byte == 0) {
            break;
        }
        let (child, used) = take_pod(rest)?;
        if used > rest.len() {
            return Err(fail("a pod is short"));
        }
        rest = &rest[used..];
        out.push(child);
    }
    Ok(out)
}

fn int_of(pod: &Pod) -> Result<i32, String> {
    if pod.type_ != SPA_INT && pod.type_ != SPA_ID && pod.type_ != SPA_BOOL || pod.body.len() < 4 {
        return Err(fail("expected an int"));
    }
    Ok(i32::from_le_bytes(pod.body[0..4].try_into().unwrap()))
}

fn text_of(pod: &Pod) -> Result<String, String> {
    if pod.type_ != SPA_STRING || pod.body.is_empty() || *pod.body.last().unwrap() != 0 {
        return Err(fail("expected a string"));
    }
    let bytes = &pod.body[..pod.body.len() - 1];
    String::from_utf8(bytes.to_vec()).map_err(|_| fail("a string is not utf-8"))
}

pub fn hello(seq: u32) -> Message {
    Message { id: 0, opcode: OP_HELLO, seq, fds: 0, payload: pod_struct(&[pod_int(CORE_VERSION)]) }
}

pub fn get_registry(seq: u32, new_id: u32) -> Message {
    Message {
        id: 0,
        opcode: OP_GET_REGISTRY,
        seq,
        fds: 0,
        payload: pod_struct(&[pod_int(REGISTRY_VERSION), pod_int(new_id as i32)]),
    }
}

pub fn sync(seq: u32, id: u32) -> Message {
    let token = (seq | ASYNC_BIT) as i32;
    Message { id: 0, opcode: OP_SYNC, seq, fds: 0, payload: pod_struct(&[pod_int(id as i32), pod_int(token)]) }
}

/// Registry `global`: id, permissions, type, version, then a dict struct.
pub fn parse_global(payload: &[u8]) -> Result<Global, String> {
    let fields = parse_struct(payload)?;
    if fields.len() < 4 {
        return Err(fail("a global is missing its type"));
    }
    let id = int_of(&fields[0])?;
    let permissions = int_of(&fields[1])?;
    let type_name = text_of(&fields[2])?;
    let version = int_of(&fields[3])?;
    if id < 0 || version < 0 {
        return Err(fail("a global id is negative"));
    }
    Ok(Global { id: id as u32, permissions: permissions as u32, type_name, version: version as u32 })
}

/// Core `done`: the id and the sequence Sync asked about, without the async bit.
pub fn parse_done(payload: &[u8]) -> Result<(u32, u32), String> {
    let fields = parse_struct(payload)?;
    if fields.len() < 2 {
        return Err(fail("done is missing its sequence"));
    }
    let id = int_of(&fields[0])?;
    let seq = int_of(&fields[1])? as u32;
    if id < 0 {
        return Err(fail("done names a negative id"));
    }
    Ok((id as u32, seq & (ASYNC_BIT - 1)))
}

/// Node globals from a registry burst. Other types are kept out: a link or a
/// port is not a frame source.
pub fn node_ids(globals: &[Global]) -> Vec<u32> {
    globals
        .iter()
        .filter(|global| global.type_name == "PipeWire:Interface:Node")
        .map(|global| global.id)
        .collect()
}

struct Pixel {
    b: usize,
    g: usize,
    r: usize,
    /// `None` is padding, ignored. `Some` is the alpha byte.
    a: Option<usize>,
    bytes: usize,
}

fn layout(format: u32) -> Result<Pixel, String> {
    let pixel = match format {
        FORMAT_BGRX => Pixel { b: 0, g: 1, r: 2, a: None, bytes: 4 },
        FORMAT_BGRA => Pixel { b: 0, g: 1, r: 2, a: Some(3), bytes: 4 },
        FORMAT_RGBX => Pixel { b: 2, g: 1, r: 0, a: None, bytes: 4 },
        FORMAT_RGBA => Pixel { b: 2, g: 1, r: 0, a: Some(3), bytes: 4 },
        FORMAT_XRGB => Pixel { b: 3, g: 2, r: 1, a: None, bytes: 4 },
        FORMAT_XBGR => Pixel { b: 1, g: 2, r: 3, a: None, bytes: 4 },
        FORMAT_ARGB => Pixel { b: 3, g: 2, r: 1, a: Some(0), bytes: 4 },
        FORMAT_ABGR => Pixel { b: 1, g: 2, r: 3, a: Some(0), bytes: 4 },
        FORMAT_BGR => Pixel { b: 0, g: 1, r: 2, a: None, bytes: 3 },
        FORMAT_RGB => Pixel { b: 2, g: 1, r: 0, a: None, bytes: 3 },
        other => return Err(format!("pipewire: format {other} is not a frame this client reads")),
    };
    Ok(pixel)
}

/// Packed BGRA. `stride` is the source row in bytes; zero means packed.
/// Alpha in an `x` format is opaque. A short buffer is refused.
pub(crate) fn decode_video(data: &[u8], format: u32, width: u32, height: u32, stride: usize) -> Result<Picture, String> {
    if width == 0 || height == 0 || width > MAX_SIDE as u32 || height > MAX_SIDE as u32 {
        return Err(fail("the frame has no size"));
    }
    let pixel = layout(format)?;
    let row = (width as usize)
        .checked_mul(pixel.bytes)
        .ok_or_else(|| fail("the frame is too large"))?;
    let stride = if stride == 0 { row } else { stride };
    if stride < row {
        return Err(fail("the stride is shorter than the row"));
    }
    let need = stride
        .checked_mul(height as usize - 1)
        .and_then(|n| n.checked_add(row))
        .ok_or_else(|| fail("the frame is too large"))?;
    if data.len() < need {
        return Err(fail("the frame is shorter than its size"));
    }
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height as usize {
        let src = &data[y * stride..y * stride + row];
        for x in 0..width as usize {
            let px = &src[x * pixel.bytes..x * pixel.bytes + pixel.bytes];
            let i = (y * width as usize + x) * 4;
            bgra[i] = px[pixel.b];
            bgra[i + 1] = px[pixel.g];
            bgra[i + 2] = px[pixel.r];
            bgra[i + 3] = pixel.a.map(|a| px[a]).unwrap_or(255);
        }
    }
    Ok(Picture { width, height, stride: width as usize * 4, bgra })
}

/// Shrink `picture` onto `width` by `height` when the source is an integer
/// multiple of that size. Equal sizes are copied. Anything else is refused,
/// so a stream that does not match the display is not stretched over it.
pub(crate) fn fit_picture(picture: &Picture, width: u32, height: u32) -> Result<Picture, String> {
    if width == 0 || height == 0 || picture.width == 0 || picture.height == 0 {
        return Err(fail("the frame has no size"));
    }
    if picture.width == width && picture.height == height {
        return Ok(picture.clone());
    }
    if picture.width % width != 0 || picture.height % height != 0 {
        return Err(fail("the stream size does not match the display"));
    }
    let fx = (picture.width / width) as usize;
    let fy = (picture.height / height) as usize;
    if fx == 0 || fy == 0 {
        return Err(fail("the stream size does not match the display"));
    }
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    let n = (fx * fy) as u64;
    let half = n / 2;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let mut sum = [0u64; 4];
            for sy in 0..fy {
                let row = (y * fy + sy) * picture.stride;
                for sx in 0..fx {
                    let at = row + (x * fx + sx) * 4;
                    let px = picture.bgra.get(at..at + 4).ok_or_else(|| fail("the frame is shorter than its size"))?;
                    for channel in 0..4 {
                        sum[channel] += u64::from(px[channel]);
                    }
                }
            }
            let at = (y * width as usize + x) * 4;
            for channel in 0..4 {
                bgra[at + channel] = ((sum[channel] + half) / n) as u8;
            }
        }
    }
    Ok(Picture { width, height, stride: width as usize * 4, bgra })
}

/// Messages a client sends before it can see the stream node, and the node
/// ids a registry burst named. `read` is one socket read; it may return
/// several messages. This does not open a socket.
pub fn handshake(read: &mut dyn FnMut() -> Result<Vec<u8>, String>) -> Result<Vec<u32>, String> {
    // Hello, GetRegistry, Sync. Id 1 is the client proxy. The registry is 2.
    // The bytes are [`opening`]; this reads until that Sync's Done.
    const REGISTRY: u32 = 2;
    let sync_seq = 2u32;
    let mut pending = Vec::new();
    let mut globals = Vec::new();
    for _ in 0..64 {
        let chunk = read()?;
        pending.extend_from_slice(&chunk);
        while pending.len() >= HEADER_LEN {
            let (message, used) = match decode(&pending) {
                Ok(parsed) => parsed,
                Err(_) if pending.len() < HEADER_LEN + 8 => break,
                Err(err) => return Err(err),
            };
            if pending.len() < used {
                break;
            }
            pending.drain(..used);
            if message.id == REGISTRY && message.opcode == OP_GLOBAL {
                globals.push(parse_global(&message.payload)?);
            }
            if message.id == 0 && message.opcode == OP_DONE && parse_done(&message.payload).map(|(_, got)| got == sync_seq).unwrap_or(false)
            {
                return Ok(node_ids(&globals));
            }
        }
    }
    Err(fail("the registry did not answer"))
}

/// The bytes Hello, GetRegistry and Sync occupy, in order. A live socket
/// writes these before it reads.
pub fn opening(seq_base: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.extend(encode(&hello(seq_base))?);
    out.extend(encode(&get_registry(seq_base + 1, 2))?);
    out.extend(encode(&sync(seq_base + 2, 0))?);
    Ok(out)
}

#[cfg(target_os = "linux")]
pub(crate) mod live {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::{opening, Message};

    pub struct Remote {
        sock: UnixStream,
        pending: Vec<u8>,
    }

    impl Remote {
        pub fn new(fd: OwnedFd) -> Result<Self, String> {
            let sock = UnixStream::from(fd);
            sock.set_read_timeout(Some(Duration::from_secs(2))).map_err(|err| format!("pipewire: {err}"))?;
            Ok(Remote { sock, pending: Vec::new() })
        }

        pub fn open(&mut self) -> Result<(), String> {
            let bytes = opening(0)?;
            self.sock.write_all(&bytes).map_err(|err| format!("pipewire: {err}"))?;
            Ok(())
        }

        pub fn read_message(&mut self) -> Result<Message, String> {
            loop {
                if let Ok((message, used)) = super::decode(&self.pending)
                    && self.pending.len() >= used
                {
                    self.pending.drain(..used);
                    return Ok(message);
                }
                let mut buf = [0u8; 8192];
                let n = self.sock.read(&mut buf).map_err(|err| format!("pipewire: {err}"))?;
                if n == 0 {
                    return Err("pipewire: the stream closed".into());
                }
                self.pending.extend_from_slice(&buf[..n]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_is_a_version_3_header_and_core_version_4() {
        let bytes = encode(&hello(0)).unwrap();
        assert_eq!(bytes.len(), 16 + 24);
        assert_eq!(&bytes[0..4], &0u32.to_le_bytes());
        // opcode 1, payload 24 bytes.
        assert_eq!(&bytes[4..8], &((1u32 << 24) | 24).to_le_bytes());
        assert_eq!(&bytes[8..16], &[0; 8]);
        // struct of one int: size 16, type struct, then the int pod for 4.
        assert_eq!(
            &bytes[16..],
            &[
                16, 0, 0, 0, 14, 0, 0, 0, // struct, body is one padded int
                4, 0, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
        let (message, used) = decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(message.opcode, OP_HELLO);
        let fields = parse_struct(&message.payload).unwrap();
        assert_eq!(int_of(&fields[0]).unwrap(), CORE_VERSION);

        let opening = opening(0).unwrap();
        assert!(opening.len() > bytes.len());
        let (registry, _) = decode(&opening[bytes.len()..]).unwrap();
        assert_eq!(registry.opcode, OP_GET_REGISTRY);
        let fields = parse_struct(&registry.payload).unwrap();
        assert_eq!((int_of(&fields[0]).unwrap(), int_of(&fields[1]).unwrap()), (REGISTRY_VERSION, 2));
    }

    #[test]
    fn a_registry_global_names_the_node_and_done_ends_the_sync() {
        let payload = pod_struct(&[
            pod_int(7),
            pod_int(0),
            pod_string("PipeWire:Interface:Node"),
            pod_int(3),
            pod_struct(&[pod_int(0)]),
        ]);
        let global = parse_global(&payload).unwrap();
        assert_eq!(global.id, 7);
        assert_eq!(global.type_name, "PipeWire:Interface:Node");
        assert_eq!(node_ids(&[global.clone(), Global { id: 1, permissions: 0, type_name: "PipeWire:Interface:Port".into(), version: 3 }]), vec![7]);

        let done = pod_struct(&[pod_int(0), pod_int((2 | ASYNC_BIT) as i32)]);
        assert_eq!(parse_done(&done).unwrap(), (0, 2));
        let message = Message { id: 0, opcode: OP_DONE, seq: 9, fds: 0, payload: done.clone() };
        let bytes = encode(&message).unwrap();
        let mut reads = std::iter::once(bytes);
        let nodes = handshake(&mut || Ok(reads.next().unwrap_or_default())).unwrap();
        // The fixture returned only Done, so no node was announced. A global
        // before Done is the node list.
        assert!(nodes.is_empty());
        let global_msg = encode(&Message { id: 2, opcode: OP_GLOBAL, seq: 1, fds: 0, payload }).unwrap();
        let done_msg = encode(&Message { id: 0, opcode: OP_DONE, seq: 4, fds: 0, payload: done }).unwrap();
        let mut burst = global_msg;
        burst.extend(done_msg);
        let mut once = Some(burst);
        let nodes = handshake(&mut || Ok(once.take().unwrap_or_default())).unwrap();
        assert_eq!(nodes, vec![7]);
    }

    #[test]
    fn bgrx_bytes_become_bgra_and_a_double_size_frame_averages() {
        let bytes = [10, 20, 30, 0xAA, 1, 2, 3, 0xBB];
        let picture = decode_video(&bytes, FORMAT_BGRX, 2, 1, 0).unwrap();
        assert_eq!(&picture.bgra[..4], &[10, 20, 30, 255]);
        assert_eq!(&picture.bgra[4..], &[1, 2, 3, 255]);

        let rgba = decode_video(&[9, 8, 7, 4], FORMAT_RGBA, 1, 1, 0).unwrap();
        assert_eq!(&rgba.bgra[..4], &[7, 8, 9, 4]);
        let bgr = decode_video(&[1, 2, 3], FORMAT_BGR, 1, 1, 4).unwrap();
        assert_eq!(&bgr.bgra[..3], &[1, 2, 3]);
        assert!(decode_video(&[0, 0, 0], FORMAT_BGRX, 1, 1, 0).is_err());
        assert!(decode_video(&[], FORMAT_BGRX, 0, 1, 0).is_err());

        // Two by two physical pixels, one logical pixel: the average.
        let block = decode_video(
            &[
                0, 0, 0, 0, 0, 0, 100, 0, //
                0, 0, 0, 0, 0, 0, 0, 0,
            ],
            FORMAT_BGRX,
            2,
            2,
            0,
        )
        .unwrap();
        let fitted = fit_picture(&block, 1, 1).unwrap();
        assert_eq!((fitted.width, fitted.height), (1, 1));
        assert_eq!(fitted.bgra[2], 25, "100 spread over four pixels");
        assert!(fit_picture(&block, 3, 1).is_err());
    }
}
