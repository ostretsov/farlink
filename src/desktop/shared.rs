//! One screen reader shared by every session of the helper process.
//!
//! Windows allows a single DXGI duplication per screen per process: when a
//! second session opened (two viewers, or one viewer's second connection) its
//! own `DuplicateOutput` failed (`E_INVALIDARG` / `E_ACCESSDENIED`) and that
//! session captured with GDI, 35–90 ms a picture instead of ~2 ms, for as long
//! as the first one stayed. Host logs showed it on office PCs.
//!
//! [`SharedSlot`] holds the one reader (`T` = the duplicator) for all session
//! threads, behind a `Mutex`. Each thread is a [`Member`]: whoever polls the
//! reader marks the screens that got a new picture ([`SharedSlot::bump`]), and
//! every member sees each such change once ([`SharedSlot::take_changed`]), so
//! no session misses a change another session's poll consumed. Pure logic,
//! no Windows types: tested everywhere.

/// The reader and the bookkeeping around it.
pub struct SharedSlot<T> {
    current: Option<Current<T>>,
    /// Ids are never reused: a member of a reader that was dropped can't be
    /// mistaken for a member of the next one.
    next_id: u64,
}

struct Current<T> {
    id: u64,
    value: T,
    users: usize,
    /// Per screen: how many new pictures were taken so far.
    pictures: Vec<u64>,
}

/// One session thread using the shared reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    id: u64,
    /// `pictures` as this member last saw them (empty = nothing seen yet).
    seen: Vec<u64>,
}

impl<T> Default for SharedSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SharedSlot<T> {
    pub const fn new() -> SharedSlot<T> {
        SharedSlot {
            current: None,
            next_id: 1,
        }
    }

    /// Use the current reader when `fits` it (e.g. made on the same desktop),
    /// else make a new one with `make` (which also says how many screens it
    /// reads). Members of a replaced reader find it gone ([`Self::get`]).
    pub fn join<E>(
        &mut self,
        fits: impl FnOnce(&T) -> bool,
        make: impl FnOnce() -> Result<(T, usize), E>,
    ) -> Result<Member, E> {
        if !self.current.as_ref().is_some_and(|c| fits(&c.value)) {
            let (value, screens) = make()?;
            self.current = Some(Current {
                id: self.next_id,
                value,
                users: 0,
                pictures: vec![0; screens],
            });
            self.next_id += 1;
        }
        let c = self.current.as_mut().expect("just made");
        c.users += 1;
        Ok(Member {
            id: c.id,
            seen: Vec::new(),
        })
    }

    /// The member stops using the reader; the last one out drops it (so a
    /// process with no session holds no duplication).
    pub fn leave(&mut self, m: &Member) {
        if let Some(c) = &mut self.current
            && c.id == m.id
        {
            c.users = c.users.saturating_sub(1);
            if c.users == 0 {
                self.current = None;
            }
        }
    }

    /// The reader stopped working (desktop switch, screens changed...): gone
    /// for everyone; each member joins again.
    pub fn drop_reader(&mut self) {
        self.current = None;
    }

    /// The reader of member `m`; `None` when it was dropped or replaced.
    pub fn get(&mut self, m: &Member) -> Option<&mut T> {
        self.current
            .as_mut()
            .filter(|c| c.id == m.id)
            .map(|c| &mut c.value)
    }

    /// Screen `screen` got a new picture (whoever polled it).
    pub fn bump(&mut self, screen: usize) {
        if let Some(c) = &mut self.current
            && let Some(p) = c.pictures.get_mut(screen)
        {
            *p += 1;
        }
    }

    /// Whether any screen got a new picture since member `m` last asked (true
    /// the first time). A member of a dropped reader: true (look again).
    pub fn take_changed(&self, m: &mut Member) -> bool {
        let Some(c) = self.current.as_ref().filter(|c| c.id == m.id) else {
            return true;
        };
        if m.seen == c.pictures {
            return false;
        }
        m.seen.clone_from(&c.pictures);
        true
    }

    /// Sessions using the reader now (tests, logs).
    pub fn users(&self) -> usize {
        self.current.as_ref().map_or(0, |c| c.users)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    /// A reader made by `made` (counts how many were made).
    fn maker(made: &mut u32, desk: &'static str) -> Result<(&'static str, usize), Infallible> {
        *made += 1;
        Ok((desk, 2))
    }

    #[test]
    fn two_sessions_share_one_reader() {
        let mut slot = SharedSlot::new();
        let mut made = 0;
        let a = slot.join(|d| *d == "Default", || maker(&mut made, "Default")).unwrap();
        let b = slot.join(|d| *d == "Default", || maker(&mut made, "Default")).unwrap();
        assert_eq!(made, 1, "the second session uses the first one's reader");
        assert_eq!(slot.users(), 2);
        assert!(slot.get(&a).is_some() && slot.get(&b).is_some());
    }

    #[test]
    fn every_session_sees_each_new_picture_once() {
        let mut slot = SharedSlot::new();
        let mut made = 0;
        let mut a = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        let mut b = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        // Both look first.
        assert!(slot.take_changed(&mut a));
        assert!(slot.take_changed(&mut b));
        assert!(!slot.take_changed(&mut a));
        // A's poll takes a new picture of screen 1: B must see it too,
        // although B's own poll will find nothing new.
        slot.bump(1);
        assert!(slot.take_changed(&mut a));
        assert!(!slot.take_changed(&mut a));
        assert!(slot.take_changed(&mut b));
        assert!(!slot.take_changed(&mut b));
        // Two changes before B looks: one "changed" for B.
        slot.bump(0);
        slot.bump(0);
        assert!(slot.take_changed(&mut b));
        assert!(!slot.take_changed(&mut b));
        slot.bump(7); // no such screen: ignored
        assert!(!slot.take_changed(&mut b));
    }

    #[test]
    fn the_last_session_out_drops_the_reader() {
        let mut slot = SharedSlot::new();
        let mut made = 0;
        let a = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        let b = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        slot.leave(&a);
        assert_eq!(slot.users(), 1);
        assert!(slot.get(&b).is_some());
        slot.leave(&b);
        assert_eq!(slot.users(), 0);
        assert!(slot.get(&b).is_none(), "no session: no duplication held");
        slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        assert_eq!(made, 2);
    }

    #[test]
    fn a_broken_reader_is_made_anew_and_old_members_cant_touch_the_new_one() {
        let mut slot = SharedSlot::new();
        let mut made = 0;
        let mut a = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        let b = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        slot.drop_reader(); // e.g. a's poll failed
        assert!(slot.get(&a).is_none() && slot.get(&b).is_none());
        assert!(slot.take_changed(&mut a), "look again after a loss");
        let c = slot.join(|_| true, || maker(&mut made, "D")).unwrap();
        assert_eq!(made, 2);
        // b still thinks it is a member of the old reader: leaving must not
        // take c's reader away.
        slot.leave(&b);
        assert!(slot.get(&c).is_some());
        assert_eq!(slot.users(), 1);
    }

    #[test]
    fn a_reader_of_another_desktop_is_replaced() {
        let mut slot = SharedSlot::new();
        let mut made = 0;
        let a = slot.join(|d| *d == "Default", || maker(&mut made, "Default")).unwrap();
        // The lock screen came: the next session joining sees another desktop.
        let w = slot
            .join(|d| *d == "Winlogon", || maker(&mut made, "Winlogon"))
            .unwrap();
        assert_eq!(made, 2);
        assert!(slot.get(&a).is_none());
        assert_eq!(slot.get(&w).map(|d| *d), Some("Winlogon"));
        assert_eq!(slot.users(), 1);
    }

    #[test]
    fn a_failed_make_leaves_nothing() {
        let mut slot: SharedSlot<u8> = SharedSlot::new();
        assert_eq!(slot.join(|_| true, || Err("busy")), Err("busy"));
        assert_eq!(slot.users(), 0);
    }
}
