//! Hot-seat seating: turn each board so the lesson's hand lands on the people
//! at the table (design: Bridge-Classroom
//! documentation/design/lesson-boards-seating-and-narrative.md §3).
//!
//! A board's **hot seat** is the hand the lesson is about. The rule is
//! bridge-wrangler's `RotationBasis::Standard`: the file's `[RotationBasis]`,
//! else `[Student]`, else `[Declarer]`, else the dealer.
//!
//! The teacher's setting says where that hand should go. The service applies
//! it per table, at deal time, because the answer depends on who sits there.

use bridge_types::Direction;

/// The hand a board's lesson is about, and whether the file says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotSeat {
    pub seat: Direction,
    /// True when a tag names it; false when it's only the dealer. Auto leaves
    /// unmarked boards (random deals) as dealt, or a lone student would be the
    /// dealer on every board.
    pub marked: bool,
    /// How many earlier boards in the set mark this same seat: the count that
    /// "in turn" takes turns by. A lesson that swaps its hand between the
    /// defenders (lead, third hand, lead…) would otherwise give each person
    /// the same role every time (Rick, 2026-12-23: West always led).
    pub turn: usize,
}

impl HotSeat {
    pub fn of_board(b: &bridge_types::Board, dealer: Direction) -> Self {
        let tag = |name: &str| {
            b.extra_tags
                .iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, v)| v.trim().chars().next())
                .and_then(Direction::from_char)
        };
        match tag("RotationBasis")
            .or_else(|| tag("Student"))
            .or(b.declarer)
        {
            Some(seat) => Self {
                seat,
                marked: true,
                turn: 0,
            },
            None => Self::dealer(dealer),
        }
    }

    pub fn dealer(dealer: Direction) -> Self {
        Self {
            seat: dealer,
            marked: false,
            turn: 0,
        }
    }
}

/// Where the hot seat goes at every table (the console's Source tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatHot {
    /// No turning: the hands stay where the file puts them.
    AsDealt,
    /// To the people at the table, taking turns board by board.
    Auto,
    /// One seat, every board.
    Seat(Direction),
    /// Two seats, alternating board by board.
    Pair(Direction, Direction),
}

impl SeatHot {
    pub fn parse(s: &str) -> Option<Self> {
        use Direction::*;
        Some(match s {
            "as-dealt" => Self::AsDealt,
            "auto" => Self::Auto,
            "N" => Self::Seat(North),
            "E" => Self::Seat(East),
            "S" => Self::Seat(South),
            "W" => Self::Seat(West),
            "NS" => Self::Pair(North, South),
            "EW" => Self::Pair(East, West),
            _ => return None,
        })
    }

    pub fn as_str(&self) -> &'static str {
        use Direction::*;
        match self {
            Self::AsDealt => "as-dealt",
            Self::Auto => "auto",
            Self::Seat(North) => "N",
            Self::Seat(East) => "E",
            Self::Seat(South) => "S",
            Self::Seat(West) => "W",
            Self::Pair(North, _) => "NS",
            Self::Pair(..) => "EW",
        }
    }

    /// Seats (0-3, clockwise) to turn board `index` (0-based in the set), given
    /// the seats people hold at this table.
    pub fn rotation(&self, hot: HotSeat, people: &[Direction], index: usize) -> u8 {
        // turns are counted per hand the file marks; unmarked boards go by position
        let index = if hot.marked { hot.turn } else { index };
        let target = match *self {
            Self::AsDealt => return 0,
            Self::Auto => {
                if !hot.marked || people.is_empty() {
                    return 0;
                }
                // clockwise from North, whatever order they sat down in
                let mut seats = people.to_vec();
                seats.sort_by_key(|d| clockwise(*d));
                seats[index % seats.len()]
            }
            Self::Seat(s) => s,
            Self::Pair(a, b) => [a, b][index % 2],
        };
        (clockwise(target) + 4 - clockwise(hot.seat)) % 4
    }
}

fn clockwise(d: Direction) -> u8 {
    match d {
        Direction::North => 0,
        Direction::East => 1,
        Direction::South => 2,
        Direction::West => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::*;

    const fn marked(seat: Direction) -> HotSeat {
        HotSeat {
            seat,
            marked: true,
            turn: 0,
        }
    }
    /// The `i`th board marking `seat`.
    const fn nth(seat: Direction, i: usize) -> HotSeat {
        HotSeat {
            seat,
            marked: true,
            turn: i,
        }
    }
    /// Where the hot seat ends up.
    fn lands(s: SeatHot, hot: HotSeat, people: &[Direction], index: usize) -> Direction {
        (0..s.rotation(hot, people, index)).fold(hot.seat, |d, _| d.next())
    }

    #[test]
    fn the_keys_round_trip() {
        for k in ["as-dealt", "auto", "N", "E", "S", "W", "NS", "EW"] {
            assert_eq!(SeatHot::parse(k).unwrap().as_str(), k);
        }
        assert_eq!(SeatHot::parse("SN"), None);
    }

    #[test]
    fn manual_seats_and_pairs() {
        assert_eq!(lands(SeatHot::AsDealt, marked(West), &[South], 3), West);
        for i in 0..4 {
            assert_eq!(lands(SeatHot::Seat(North), marked(East), &[], i), North);
        }
        let ew = SeatHot::parse("EW").unwrap();
        let got: Vec<_> = (0..4).map(|i| lands(ew, nth(South, i), &[], i)).collect();
        assert_eq!(got, [East, West, East, West]);
    }

    #[test]
    fn auto_shares_the_hot_seat_among_the_people() {
        let run = |people: &[Direction]| -> Vec<Direction> {
            (0..4)
                .map(|i| lands(SeatHot::Auto, nth(West, i), people, i))
                .collect()
        };
        assert_eq!(run(&[South]), [South; 4]);
        assert_eq!(run(&[South, North]), [North, South, North, South]);
        // two who aren't partners take turns too
        assert_eq!(run(&[East, North]), [North, East, North, East]);
        assert_eq!(run(&[South, West, North]), [North, South, West, North]);
        assert_eq!(run(&[South, West, North, East]), [North, East, South, West]);
        // nobody yet: as dealt
        assert_eq!(run(&[]), [West; 4]);
    }

    #[test]
    fn in_turn_counts_each_marked_hand_separately() {
        // a defence lesson: the opening leader's hand (W), then third hand's (E), …
        let pbn: String = ["W", "W", "E", "W", "E", "W", "E", "E"]
            .iter()
            .enumerate()
            .map(|(i, s)| format!("[Board \"{}\"]\n[Dealer \"S\"]\n[Vulnerable \"None\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n[Student \"{s}\"]\n\n", i + 1))
            .collect();
        let boards = crate::sessions::parse_boards(&pbn).unwrap();
        let turns: Vec<_> = boards.iter().map(|b| b.hot_seat.turn).collect();
        assert_eq!(turns, [0, 1, 0, 2, 1, 3, 2, 3]);
        let got: Vec<_> = boards
            .iter()
            .enumerate()
            .map(|(i, b)| lands(SeatHot::Auto, b.hot_seat, &[East, West], i))
            .collect();
        // each person gets the lead's hand and third hand's in turn
        assert_eq!(got, [East, West, East, East, West, West, East, West]);
    }

    #[test]
    fn auto_leaves_boards_without_a_marked_hand_as_dealt() {
        let hot = HotSeat::dealer(East);
        assert_eq!(SeatHot::Auto.rotation(hot, &[South], 0), 0);
        // the teacher's own choice still turns them
        assert_eq!(lands(SeatHot::Seat(South), hot, &[South], 0), South);
    }

    #[test]
    fn the_files_hot_seat() {
        let hot = |tags: &str| {
            let pbn = format!("[Board \"1\"]\n[Dealer \"N\"]\n[Vulnerable \"None\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n{tags}");
            crate::sessions::parse_boards(&pbn).unwrap()[0].hot_seat
        };
        assert_eq!(hot(""), HotSeat::dealer(North));
        assert_eq!(hot("[Declarer \"E\"]\n"), marked(East));
        assert_eq!(hot("[Declarer \"E\"]\n[Student \"W\"]\n"), marked(West));
        assert_eq!(
            hot("[Student \"W\"]\n[RotationBasis \"S\"]\n"),
            marked(South)
        );
        assert_eq!(
            hot("[Declarer \"?\"]\n[Student \"\"]\n"),
            HotSeat::dealer(North)
        );
    }
}
