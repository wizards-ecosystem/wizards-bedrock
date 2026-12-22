use crate::{AREAS, Area, CLAIM_BYTES, Claim, Malformed, Request};

const CLAIM: Claim = Claim {
    index: 0x0102_0304,
    generation: 0x1112_1314_1516_1718,
    word: 0x2122_2324_2526_2728,
};

#[test]
fn a_request_has_one_form_and_any_other_is_refused() {
    let area = Area::new(AREAS - 1).expect("the last area");
    for request in [
        Request::Listen { port: 0xfffe },
        Request::Adopt { area, claim: CLAIM },
        Request::Close { area },
    ] {
        let (kind, bytes) = request.encode();
        assert_eq!(Request::decode(kind, &bytes), Ok(request));
        assert_eq!(Request::decode(kind, &bytes[1..]), Err(Malformed));
        for at in 0..CLAIM_BYTES {
            let mut other = bytes;
            other[at] ^= 0x80;
            // Another accepted request must be one that encodes to exactly these bytes.
            if let Ok(accepted) = Request::decode(kind, &other) {
                assert_ne!(accepted, request, "byte {at} is ignored");
                assert_eq!(accepted.encode(), (kind, other));
            }
        }
    }
    let mut outside = Request::Close { area }.encode();
    outside.1[0] = AREAS as u8;
    assert_eq!(Request::decode(outside.0, &outside.1), Err(Malformed));
    for kind in (0..=u16::MAX).filter(|kind| !(1..=3).contains(kind)) {
        assert_eq!(Request::decode(kind, &[0; CLAIM_BYTES]), Err(Malformed));
    }
}
