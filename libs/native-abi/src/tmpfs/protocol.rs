use super::{
    CLOSE, COMMAND_AT, CREATE, DATA_AT, LENGTH_AT, LOOKUP, OFFSET_AT, OK, PACKET, PAYLOAD, READ,
    REFUSED, RESPONSE_LENGTH_AT, SHUTDOWN, TOKEN_AT, TRUNCATE, UNLINK, VERSION, VERSION_SHIFT,
    WRITE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtocolError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Create(&'a [u8]),
    Lookup(&'a [u8]),
    Read {
        token: u64,
        offset: u64,
        length: usize,
    },
    Write {
        token: u64,
        offset: u64,
        bytes: &'a [u8],
    },
    Truncate {
        token: u64,
        length: u64,
    },
    Unlink {
        token: u64,
    },
    Close {
        token: u64,
    },
    Shutdown,
}

fn word(packet: &[u8; PACKET], at: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&packet[at..at + 8]);
    u64::from_le_bytes(bytes)
}

fn put(packet: &mut [u8; PACKET], at: usize, value: u64) {
    packet[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

impl<'a> Request<'a> {
    pub fn decode(packet: &'a [u8; PACKET]) -> Result<Self, ProtocolError> {
        let command = word(packet, COMMAND_AT);
        if command >> VERSION_SHIFT != VERSION {
            return Err(ProtocolError);
        }
        let token = word(packet, TOKEN_AT);
        let offset = word(packet, OFFSET_AT);
        let length = || {
            usize::try_from(word(packet, LENGTH_AT))
                .ok()
                .filter(|&n| n <= PAYLOAD)
                .ok_or(ProtocolError)
        };
        let bytes = |length: usize| &packet[DATA_AT..DATA_AT + length];
        match command & u64::from(u32::MAX) {
            CREATE => Ok(Self::Create(bytes(length()?))),
            LOOKUP => Ok(Self::Lookup(bytes(length()?))),
            READ => Ok(Self::Read {
                token,
                offset,
                length: length()?,
            }),
            WRITE => Ok(Self::Write {
                token,
                offset,
                bytes: bytes(length()?),
            }),
            TRUNCATE => Ok(Self::Truncate {
                token,
                length: offset,
            }),
            UNLINK => Ok(Self::Unlink { token }),
            CLOSE => Ok(Self::Close { token }),
            SHUTDOWN => Ok(Self::Shutdown),
            _ => Err(ProtocolError),
        }
    }

    pub fn encode(self) -> Result<[u8; PACKET], ProtocolError> {
        let (op, token, offset, length, bytes) = match self {
            Self::Create(name) => (CREATE, 0, 0, name.len(), name),
            Self::Lookup(name) => (LOOKUP, 0, 0, name.len(), name),
            Self::Read {
                token,
                offset,
                length,
            } => (READ, token, offset, length, &[][..]),
            Self::Write {
                token,
                offset,
                bytes,
            } => (WRITE, token, offset, bytes.len(), bytes),
            Self::Truncate { token, length } => (TRUNCATE, token, length, 0, &[][..]),
            Self::Unlink { token } => (UNLINK, token, 0, 0, &[][..]),
            Self::Close { token } => (CLOSE, token, 0, 0, &[][..]),
            Self::Shutdown => (SHUTDOWN, 0, 0, 0, &[][..]),
        };
        if length > PAYLOAD {
            return Err(ProtocolError);
        }
        let mut packet = [0; PACKET];
        put(&mut packet, COMMAND_AT, (VERSION << VERSION_SHIFT) | op);
        put(&mut packet, TOKEN_AT, token);
        put(&mut packet, OFFSET_AT, offset);
        put(&mut packet, LENGTH_AT, length as u64);
        packet[DATA_AT..DATA_AT + bytes.len()].copy_from_slice(bytes);
        Ok(packet)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    Refused,
    Opened(u64),
    Read(&'a [u8]),
    Written(usize),
    Done,
}

impl<'a> Response<'a> {
    pub fn decode(packet: &'a [u8; PACKET], request: Request<'_>) -> Result<Self, ProtocolError> {
        let command = word(packet, COMMAND_AT);
        if command >> VERSION_SHIFT != VERSION {
            return Err(ProtocolError);
        }
        match command & u64::from(u32::MAX) {
            REFUSED => return Ok(Self::Refused),
            OK => {}
            _ => return Err(ProtocolError),
        }
        match request {
            Request::Create(_) | Request::Lookup(_) => {
                let token = word(packet, TOKEN_AT);
                if token == 0 {
                    return Err(ProtocolError);
                }
                Ok(Self::Opened(token))
            }
            Request::Read { length, .. } => {
                let count =
                    usize::try_from(word(packet, RESPONSE_LENGTH_AT)).map_err(|_| ProtocolError)?;
                if count > length || count > PAYLOAD {
                    return Err(ProtocolError);
                }
                Ok(Self::Read(&packet[DATA_AT..DATA_AT + count]))
            }
            Request::Write { bytes, .. } => {
                let count =
                    usize::try_from(word(packet, RESPONSE_LENGTH_AT)).map_err(|_| ProtocolError)?;
                if count > bytes.len() {
                    return Err(ProtocolError);
                }
                Ok(Self::Written(count))
            }
            _ => Ok(Self::Done),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_refuse_invalid_wire_values() {
        let request = Request::Write {
            token: 9,
            offset: 4,
            bytes: b"data",
        };
        let mut packet = request.encode().unwrap();
        assert_eq!(Request::decode(&packet), Ok(request));
        put(&mut packet, LENGTH_AT, (PAYLOAD + 1) as u64);
        assert_eq!(Request::decode(&packet), Err(ProtocolError));
        put(
            &mut packet,
            COMMAND_AT,
            ((VERSION + 1) << VERSION_SHIFT) | WRITE,
        );
        assert_eq!(Request::decode(&packet), Err(ProtocolError));
        put(&mut packet, COMMAND_AT, (VERSION << VERSION_SHIFT) | 99);
        assert_eq!(Request::decode(&packet), Err(ProtocolError));
        assert_eq!(
            Request::Read {
                token: 1,
                offset: 0,
                length: PAYLOAD + 1
            }
            .encode(),
            Err(ProtocolError)
        );

        let mut reply = [0; PACKET];
        put(&mut reply, COMMAND_AT, VERSION << VERSION_SHIFT);
        put(&mut reply, RESPONSE_LENGTH_AT, 5);
        assert_eq!(Response::decode(&reply, request), Err(ProtocolError));
        put(&mut reply, RESPONSE_LENGTH_AT, 4);
        assert_eq!(Response::decode(&reply, request), Ok(Response::Written(4)));
        put(
            &mut reply,
            COMMAND_AT,
            ((VERSION + 1) << VERSION_SHIFT) | REFUSED,
        );
        assert_eq!(Response::decode(&reply, request), Err(ProtocolError));
        put(&mut reply, COMMAND_AT, (VERSION << VERSION_SHIFT) | REFUSED);
        assert_eq!(Response::decode(&reply, request), Ok(Response::Refused));
    }
}
