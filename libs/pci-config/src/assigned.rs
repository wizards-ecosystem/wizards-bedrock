use crate::{Address, Class, HeaderType};

const DISPLAY: u8 = 3;

// Whether a function shares neither its slot nor its link with another, so all it sends passes the
// remapping unit under its own number. `near` says that it is on bus 0 or behind a bridge there that
// is alone in its slot, since the functions of one slot may forward requests to each other.
pub const fn is_assignable(at: Address, header: HeaderType, class: Class, near: bool) -> bool {
    let alone = !header.is_multifunction() && at.function() == 0;
    header.layout() == 0 && class.class != DISPLAY && alone && near
}
