use super::*;

const CAPABILITY: u16 = 0x80;
const CONTROL: usize = 0x88 / 4;
const COMMAND: usize = header::COMMAND as usize / 4;
const BAR: usize = header::BAR0 as usize / 4;

#[test]
fn a_reset_returns_the_configuration_only_of_a_function_that_lost_it() {
    let function = Address::new(0, 5, 0, 0).unwrap();
    for resets in [true, false] {
        let mut words = [0u32; HEADER_BYTES as usize / 4];
        words[0] = 0x0010_1b36;
        words[COMMAND] = u32::from(command::MEMORY_SPACE | command::BUS_MASTER) | 1 << 20;
        words[0x34 / 4] = u32::from(CAPABILITY);
        words[BAR..BAR + 2].copy_from_slice(&[0xfebd_4004, 1]);
        words[usize::from(CAPABILITY) / 4] = 0x0092_0010;
        words[CONTROL - 1] = 1 << 28;
        words[CONTROL] = 0x2810;

        let mut functions = FunctionClaims::<1>::new();
        let owner = functions.claim(function, HeaderType::from_bits(0)).unwrap();
        let state = fence_bus_master(&mut functions, &owner, |at, operation| {
            let word = &mut words[usize::from(at.offset()) / 4];
            if let CommandAccess::Write(value) = operation {
                *word = u32::from(value);
            }
            Some(*word)
        })
        .unwrap();
        let read = |offset: u16| Some(words[usize::from(offset) / 4]);
        let found = Capabilities::open(HeaderType::from_bits(0), |_| Some(1 << 20 | 0x80));
        let capability = found.unwrap().next(read).unwrap().unwrap();
        let offered = FunctionLevelReset::read(capability, read).unwrap();

        let mut access = |at: Address, operation| {
            let word = usize::from(at.offset()) / 4;
            if let ResetAccess::Write(value) = operation {
                words[word] = value;
                if resets && word == CONTROL && value & 1 << 15 != 0 {
                    words[COMMAND] = 0;
                    words[BAR..BAR + 2].copy_from_slice(&[4, 0]);
                    words[CONTROL] = 0x2810;
                }
            }
            Some(words[word])
        };
        let started = begin_reset(&functions, &owner, &state, offered, &mut access);
        let resetting = started.unwrap().unwrap();
        let finished = finish_reset(&functions, &owner, &state, &resetting, &mut access);
        if resets {
            assert_eq!(finished, Ok(Some(())));
            assert_eq!(words[BAR..BAR + 2], [0xfebd_4004, 1]);
            assert_eq!(words[COMMAND] as u16, command::MEMORY_SPACE);
            assert_eq!(words[CONTROL], 0x2010);
        } else {
            assert_eq!(finished, Err(EnableError::Changed(command::MEMORY_SPACE)));
        }
    }
}
