const NAME: u8 = 0x08;
const BYTE: u8 = 0x0a;
const DWORD: u8 = 0x0c;
const STRING: u8 = 0x0d;
const BUFFER: u8 = 0x11;
const PACKAGE: u8 = 0x12;
const LENGTH_BYTES: usize = 2;

pub(crate) struct Writer<'a> {
    bytes: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    pub(crate) fn written(&self) -> usize {
        self.at
    }

    pub(crate) fn raw(&mut self, bytes: &[u8]) {
        self.bytes[self.at..self.at + bytes.len()].copy_from_slice(bytes);
        self.at += bytes.len();
    }

    pub(crate) fn name(&mut self, segment: [u8; 4]) {
        self.raw(&[NAME]);
        self.raw(&segment);
    }

    pub(crate) fn byte(&mut self, value: u8) {
        self.raw(&[BYTE, value]);
    }

    pub(crate) fn dword(&mut self, value: u32) {
        self.raw(&[DWORD]);
        self.raw(&value.to_le_bytes());
    }

    pub(crate) fn string(&mut self, value: &str) {
        self.raw(&[STRING]);
        self.raw(value.as_bytes());
        self.raw(&[0]);
    }

    // Every length takes the two-byte form, which holds up to 4095 bytes including itself.
    pub(crate) fn block(&mut self, opcode: &[u8], body: impl FnOnce(&mut Self)) {
        self.raw(opcode);
        let start = self.at;
        self.raw(&[0; LENGTH_BYTES]);
        body(self);
        let length = self.at - start;
        self.bytes[start] = 1 << 6 | (length & 0x0f) as u8;
        self.bytes[start + 1] = (length >> 4) as u8;
    }

    pub(crate) fn package(&mut self, elements: u8, body: impl FnOnce(&mut Self)) {
        self.block(&[PACKAGE], |package| {
            package.raw(&[elements]);
            body(package);
        });
    }

    pub(crate) fn buffer<const N: usize>(&mut self, bytes: &[u8; N]) {
        self.block(&[BUFFER], |buffer| {
            buffer.dword(N as u32);
            buffer.raw(bytes);
        });
    }
}
