use super::{Deserializable, Error};

/// The constructor id of `msg_container`.
pub const ID: u32 = 0x73f1f8dc;

/// One message in a container, its body borrowed from the container.
pub struct Message<'a> {
    /// The inner message's own msg_id, the one acks and `rpc_result` refer to.
    pub msg_id: i64,
    /// The inner message's seq_no: odd for a content-related message, which needs an ack, even otherwise.
    pub seq_no: i32,
    /// The message's TL bytes.
    pub body: &'a [u8],
}

/// The messages of a whole `msg_container` object, in order, read from after its constructor id (which isn't
/// checked). Fails with [`Error::UnexpectedEof`] when a message runs past the end.
pub fn parse(body: &[u8]) -> Result<Vec<Message<'_>>, Error> {
    let mut buf = body.get(4..).ok_or(Error::UnexpectedEof)?;
    let count = u32::deserialize(&mut buf)?;
    // `count` comes from the network: a message takes 16 bytes or more, so the input caps the allocation.
    let mut messages = Vec::with_capacity((count as usize).min(buf.len() / 16));
    for _ in 0..count {
        let msg_id = i64::deserialize(&mut buf)?;
        let seq_no = i32::deserialize(&mut buf)?;
        let len = u32::deserialize(&mut buf)? as usize;
        if buf.len() < len {
            return Err(Error::UnexpectedEof);
        }
        let (body, rest) = buf.split_at(len);
        buf = rest;
        messages.push(Message { msg_id, seq_no, body });
    }
    Ok(messages)
}
