use core::str;

use native_abi::CONSOLE_BYTES;
use native_abi::ring::{Opcode, Submission};
use witness_rt::{Data, Entry};

use crate::boot_directory;
use crate::boot_program::{BootGrants, Failure, Session};

const LINE_BYTES: usize = 64;

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let (mut session, mut data, grants) = BootGrants::open(entry)?;
    let input = grants.input.ok_or(Failure::Bootstrap)?;
    let console = Console(grants.console.ok_or(Failure::Bootstrap)?);
    let request = Submission::about(Opcode::ReadInput, 0, input, 0);
    let mut line = [0; LINE_BYTES];
    let mut length = 0;
    console.write(
        &mut session,
        &mut data,
        "Type help for commands.\nbedrock> ",
    )?;
    loop {
        let scalar = session.submit(request)?.value;
        let character = u32::try_from(scalar)
            .ok()
            .and_then(char::from_u32)
            .ok_or(Failure::Bootstrap)?;
        match character {
            '\n' => {
                console.write(&mut session, &mut data, "\n")?;
                let command = str::from_utf8(&line[..length]).map_err(|_| Failure::Bootstrap)?;
                console.command(&mut session, &mut data, grants.directory, command.trim())?;
                length = 0;
                console.write(&mut session, &mut data, "bedrock> ")?;
            }
            '\u{8}' if length != 0 => {
                let text = str::from_utf8(&line[..length]).map_err(|_| Failure::Bootstrap)?;
                length = text.char_indices().next_back().map_or(0, |(at, _)| at);
                console.write(&mut session, &mut data, "\u{8}")?;
            }
            character if !character.is_control() && length + character.len_utf8() <= line.len() => {
                let text = character.encode_utf8(&mut line[length..]);
                length += text.len();
                console.write(&mut session, &mut data, text)?;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Console(pub(super) u64);

impl Console {
    pub(super) fn write(
        self,
        session: &mut Session,
        data: &mut Data,
        mut text: &str,
    ) -> Result<(), Failure> {
        while !text.is_empty() {
            let length = text.floor_char_boundary(CONSOLE_BYTES);
            let (chunk, rest) = text.split_at(length);
            data.write(0, chunk.as_bytes());
            let request =
                Submission::about(Opcode::WriteConsole, 0, self.0, 0).bytes(0, 0, length as u32);
            if session.submit(request)?.value != length as u64 {
                return Err(Failure::Bootstrap);
            }
            text = rest;
        }
        Ok(())
    }

    fn command(
        self,
        session: &mut Session,
        data: &mut Data,
        directory: Option<u64>,
        command: &str,
    ) -> Result<(), Failure> {
        match command {
            "" => Ok(()),
            "help" => self.write(
                session,
                data,
                "help  Show commands\nls    List the boot volume\n",
            ),
            "ls" => {
                let Some(handle) = directory else {
                    return self.write(session, data, "Boot volume unavailable.\n");
                };
                let listing = boot_directory::list(
                    session,
                    data,
                    handle,
                    |session, data, name, directory| {
                        let mut line = [0; u8::MAX as usize + 2];
                        for (out, &byte) in line.iter_mut().zip(name) {
                            *out = if byte.is_ascii_graphic() || byte == b' ' {
                                byte
                            } else {
                                b'?'
                            };
                        }
                        let mut end = name.len();
                        if directory {
                            line[end] = b'/';
                            end += 1;
                        }
                        line[end] = b'\n';
                        let text = str::from_utf8(&line[..=end]).map_err(|_| Failure::Bootstrap)?;
                        self.write(session, data, text)
                    },
                );
                match listing {
                    Ok(()) => Ok(()),
                    Err(_) => self.write(session, data, "Could not read the boot directory.\n"),
                }
            }
            _ => self.write(session, data, "Unknown command. Type help for commands.\n"),
        }
    }
}
