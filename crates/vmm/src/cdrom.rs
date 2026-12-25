//! Commands of a DVD drive with a disc that cannot be changed. Only what
//! firmware, Windows and Linux use to read data discs.

pub const SECTOR: usize = 2048;
/// 80 minutes. Anything larger is a DVD.
const CD_SECTORS: u32 = 80 * 60 * 75;
const DVD_ROM: u16 = 0x10;
const CD_ROM: u16 = 0x08;

const ILLEGAL_REQUEST: u8 = 5;
const INVALID_COMMAND: u8 = 0x20;
const OUT_OF_RANGE: u8 = 0x21;
const INVALID_FIELD: u8 = 0x24;
const NO_SAVED_PAGES: u8 = 0x39;

/// Why a command failed: sense key, code and qualifier.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Sense(pub u8, pub u8, pub u8);
/// The disc could not be read.
pub const UNREADABLE: Sense = Sense(3, 0x11, 0);

#[derive(Debug, PartialEq)]
pub enum Reply {
    Data(Vec<u8>),
    /// Send these sectors.
    Read {
        sector: u32,
        count: u32,
    },
    Error(Sense),
}

fn be16(bytes: &[u8]) -> usize {
    usize::from(u16::from_be_bytes([bytes[0], bytes[1]]))
}
fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}
/// Put the length of what follows into the first bytes.
fn with_length16(mut data: Vec<u8>) -> Vec<u8> {
    let len = (data.len() - 2) as u16;
    data[..2].copy_from_slice(&len.to_be_bytes());
    data
}
/// Minute, second and frame of a sector.
fn msf(sector: u32) -> [u8; 4] {
    let at = sector + 150;
    [
        0,
        (at / 75 / 60) as u8,
        (at / 75 % 60) as u8,
        (at % 75) as u8,
    ]
}

/// `sense` explains the last error to the guest.
pub fn command(cdb: &[u8; 16], sectors: u32, sense: &mut Sense) -> Reply {
    let last = std::mem::take(sense);
    let reply = answer(cdb, sectors, last)
        .unwrap_or_else(|(code, qualifier)| Reply::Error(Sense(ILLEGAL_REQUEST, code, qualifier)));
    if let Reply::Error(error) = reply {
        *sense = error;
    }
    reply
}

fn answer(cdb: &[u8; 16], sectors: u32, last: Sense) -> Result<Reply, (u8, u8)> {
    let invalid = Err((INVALID_FIELD, 0));
    let read = |sector: u32, count: u32| {
        if sector > sectors || count > sectors - sector {
            return Err((OUT_OF_RANGE, 0));
        }
        Ok(Reply::Read { sector, count })
    };
    let dvd = sectors > CD_SECTORS;
    // The answer, and how much of it the guest has room for.
    let (mut data, room) = match cdb[0] {
        // Ready, start or stop, lock, seek, verify, speed.
        0x00 | 0x1b | 0x1e | 0x2b | 0x2f | 0xbb => (Vec::new(), 0),
        0x03 => {
            let mut sense = vec![0; 18];
            sense[0] = 0x70;
            (sense[2], sense[12], sense[13]) = (last.0, last.1, last.2);
            sense[7] = 10;
            (sense, cdb[4].into())
        }
        0x12 if cdb[1] & 1 != 0 => return invalid,
        0x12 => {
            let mut data = vec![5, 0x80, 0, 0x21, 31, 0, 0, 0];
            data.extend_from_slice(b"BlueVM  DVD-ROM         1.0 ");
            (data, be16(&cdb[3..]))
        }
        0x1a | 0x5a => {
            if cdb[2] >> 6 == 3 {
                return Err((NO_SAVED_PAGES, 0));
            }
            let page: &[u8] = match cdb[2] & 0x3f {
                1 => &[1, 6, 0, 5, 0, 0, 0, 0],
                // Reads discs, can lock them, has a tray.
                0x2a => &[
                    0x2a, 18, 0x3b, 0, 0x71, 0x60, 0x29, 0, 0x16, 0, 0, 2, 2, 0, 0x16, 0, 0, 0, 0,
                    0,
                ],
                _ => return invalid,
            };
            if cdb[0] == 0x1a {
                let mut data = vec![0, 0, 0x80, 0];
                data.extend_from_slice(page);
                data[0] = data.len() as u8 - 1;
                (data, cdb[4].into())
            } else {
                let mut data = vec![0; 8];
                data.extend_from_slice(page);
                (with_length16(data), be16(&cdb[7..]))
            }
        }
        0x25 => {
            let last = sectors.saturating_sub(1).to_be_bytes();
            ([last, (SECTOR as u32).to_be_bytes()].concat(), 8)
        }
        0x28 => return read(be32(&cdb[2..]), be16(&cdb[7..]) as u32),
        0xa8 => return read(be32(&cdb[2..]), be32(&cdb[6..])),
        0xbe => {
            let count = u32::from_be_bytes([0, cdb[6], cdb[7], cdb[8]]);
            return match cdb[9] & 0xf8 {
                0 => Ok(Reply::Data(Vec::new())),
                // Only the data, without what surrounds it on the disc.
                0x10 => read(be32(&cdb[2..]), count),
                _ => invalid,
            };
        }
        0x43 => (contents(cdb, sectors)?, be16(&cdb[7..])),
        0x46 => (features(cdb, dvd), be16(&cdb[7..])),
        0x4a if cdb[1] & 1 == 0 => return invalid,
        0x4a => {
            // Nothing has changed, and there is a disc.
            let data = if cdb[4] & 1 << 4 != 0 {
                vec![0, 6, 4, 0x10, 0, 2, 0, 0]
            } else {
                vec![0, 2, 0x80, 0x10]
            };
            (data, be16(&cdb[7..]))
        }
        0x51 if cdb[1] & 7 != 0 => return invalid,
        0x51 => {
            let mut data = vec![0; 34];
            data[1..8].copy_from_slice(&[32, 0xe, 1, 1, 1, 1, 0x20]);
            (data, be16(&cdb[7..]))
        }
        0xad => (dvd_structure(cdb, sectors, dvd)?, be16(&cdb[8..])),
        0xbd => (vec![0, 0, 0, 0, 0, 1, 0, 0], be16(&cdb[8..])),
        _ => return Err((INVALID_COMMAND, 0)),
    };
    data.truncate(room);
    Ok(Reply::Data(data))
}

/// Table of contents: one session with one data track.
fn contents(cdb: &[u8; 16], sectors: u32) -> Result<Vec<u8>, (u8, u8)> {
    const LEAD_OUT: u8 = 0xaa;
    let time = cdb[1] & 2 != 0;
    let address = |sector: u32| {
        if time {
            msf(sector)
        } else {
            sector.to_be_bytes()
        }
    };
    let format = match cdb[2] & 0xf {
        0 => cdb[9] >> 6,
        format => format,
    };
    let mut data = vec![0, 0, 1, 1];
    match format {
        0 => {
            let first = cdb[6];
            if first > 1 && first != LEAD_OUT {
                return Err((INVALID_FIELD, 0));
            }
            if first <= 1 {
                data.extend([0, 0x14, 1, 0]);
                data.extend(address(0));
            }
            data.extend([0, 0x14, LEAD_OUT, 0]);
            data.extend(address(sectors));
        }
        1 => {
            data.extend([0, 0x14, 1, 0]);
            data.extend(address(0));
        }
        2 => {
            let mut point = |point: u8, at: [u8; 4]| {
                data.extend([1, 0x14, 0, point, 0, 0, 0]);
                data.extend(at);
            };
            point(0xa0, [0, 1, 0, 0]);
            point(0xa1, [0, 1, 0, 0]);
            point(0xa2, address(sectors));
            point(1, address(0));
        }
        _ => return Err((INVALID_FIELD, 0)),
    }
    Ok(with_length16(data))
}

/// What the drive can do, and which kind of disc is in it.
fn features(cdb: &[u8; 16], dvd: bool) -> Vec<u8> {
    let profile = if dvd { DVD_ROM } else { CD_ROM }.to_be_bytes();
    let first = be16(&cdb[2..]) as u16;
    let current = |is: bool| u8::from(is);
    let list: [(u16, Vec<u8>); 4] = [
        (
            0, // profiles
            vec![
                0,
                0,
                3,
                8,
                0,
                0x10,
                current(dvd),
                0,
                0,
                0x08,
                current(!dvd),
                0,
            ],
        ),
        (1, vec![0, 1, 0xb, 8, 0, 0, 0, 8, 1, 0, 0, 0]), // SATA
        (3, vec![0, 3, 3, 4, 0x29, 0, 0, 0]),            // tray
        (0x10, vec![0, 0x10, 1, 8, 0, 0, 8, 0, 0, 0x10, 0, 0]), // readable
    ];
    let mut data = vec![0; 8];
    data[6..8].copy_from_slice(&profile);
    for (code, feature) in list {
        let wanted = match cdb[1] & 3 {
            2 => code == first,
            _ => code >= first,
        };
        if wanted {
            data.extend(feature);
        }
    }
    let len = data.len() as u32 - 4;
    data[..4].copy_from_slice(&len.to_be_bytes());
    data
}

fn dvd_structure(cdb: &[u8; 16], sectors: u32, dvd: bool) -> Result<Vec<u8>, (u8, u8)> {
    const START: u32 = 0x3_0000;
    if cdb[1] & 0xf != 0 || !dvd {
        return Err((INVALID_FIELD, 0));
    }
    let mut data = vec![0; 4];
    match cdb[7] {
        0 if cdb[6] == 0 => {
            data.extend([1, 0x0f, 1, 0]);
            data.extend(START.to_be_bytes());
            data.extend((START + sectors - 1).to_be_bytes());
            data.extend([0; 4]);
            data.resize(4 + SECTOR, 0);
        }
        1 => data.extend([0; 4]), // no copy protection
        4 => data.resize(4 + SECTOR, 0),
        _ => return Err((INVALID_FIELD, 0)),
    }
    Ok(with_length16(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISC: u32 = 4_417_000;

    fn send(cdb: &[u8], sectors: u32) -> (Reply, Sense) {
        let mut full = [0; 16];
        full[..cdb.len()].copy_from_slice(cdb);
        let mut sense = Sense(9, 9, 9);
        let reply = command(&full, sectors, &mut sense);
        (reply, sense)
    }
    fn data(cdb: &[u8], sectors: u32) -> Vec<u8> {
        match send(cdb, sectors) {
            (Reply::Data(data), Sense(0, 0, 0)) => data,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reads_stay_on_the_disc() {
        let read = |sector: u32, count: u16| {
            let mut cdb = [0x28, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            cdb[2..6].copy_from_slice(&sector.to_be_bytes());
            cdb[7..9].copy_from_slice(&count.to_be_bytes());
            send(&cdb, DISC)
        };
        let whole = Reply::Read {
            sector: DISC - 8,
            count: 8,
        };
        assert_eq!(read(DISC - 8, 8), (whole, Sense::default()));
        for (sector, count) in [(DISC - 7, 8), (DISC + 1, 0), (u32::MAX, 1)] {
            let error = Sense(5, OUT_OF_RANGE, 0);
            assert_eq!(read(sector, count), (Reply::Error(error), error));
        }
        assert_eq!(
            data(&[0x25], DISC),
            [(DISC - 1).to_be_bytes(), 2048u32.to_be_bytes()].concat()
        );
    }

    #[test]
    fn an_error_is_explained_once() {
        let mut sense = Sense::default();
        let mut send = |cdb: [u8; 16]| command(&cdb, DISC, &mut sense);
        let mut unknown = [0; 16];
        unknown[0] = 0xff;
        let mut request = [0; 16];
        (request[0], request[4]) = (3, 252);
        assert_eq!(send(unknown), Reply::Error(Sense(5, INVALID_COMMAND, 0)));
        for code in [INVALID_COMMAND, 0] {
            let Reply::Data(data) = send(request) else {
                panic!("no sense data")
            };
            assert_eq!((data.len(), data[12]), (18, code));
        }
    }

    #[test]
    fn answers_fit_the_guests_buffer() {
        for (cdb, len) in [
            (&[0x12, 0, 0, 0, 36][..], 36),
            (&[0x12, 0, 0, 0, 5], 5),
            (&[0x5a, 0, 0x2a, 0, 0, 0, 0, 0, 255], 28),
            (&[0x5a, 0, 0x2a, 0, 0, 0, 0, 0, 8], 8),
            (&[0x43, 0, 0, 0, 0, 0, 0, 0, 12], 12),
            (&[0x43, 0, 0, 0, 0, 0, 0, 1, 0], 20),
            (&[0x43, 2, 2, 0, 0, 0, 0, 1, 0], 48),
            (&[0x46, 0, 0, 0, 0, 0, 0, 0, 8], 8),
            (&[0x46, 2, 0, 3, 0, 0, 0, 1, 0], 16),
            (&[0x4a, 1, 0, 0, 0x10, 0, 0, 0, 8], 8),
            (&[0xad, 0, 0, 0, 0, 0, 0, 0, 255, 255], 2052),
            (&[0x00], 0),
        ] {
            assert_eq!(data(cdb, DISC).len(), len, "{cdb:x?}");
        }
        // The kind of disc depends on its size.
        for (sectors, profile) in [(1000, CD_ROM), (DISC, DVD_ROM)] {
            let answer = data(&[0x46, 0, 0, 0, 0, 0, 0, 0, 8], sectors);
            assert_eq!(answer[6..], profile.to_be_bytes());
        }
    }

    #[test]
    fn hostile_commands_do_not_panic() {
        let mut seed = 1u64;
        for _ in 0..200_000 {
            let mut cdb = [0; 16];
            for byte in &mut cdb {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                *byte = (seed >> 56) as u8;
            }
            for sectors in [1, DISC, u32::MAX / 4] {
                command(&cdb, sectors, &mut Sense::default());
            }
        }
    }
}
