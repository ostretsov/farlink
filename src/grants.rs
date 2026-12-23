//! The relay server's saved state: admin password, enrolled machines and
//! temporary access links ("grants"). Pure logic, no networking.

use crate::proto::{AgentMsg, Announcement, MonitorInfo};
use crate::util::{constant_time_eq, random_code, random_token, sha256_hex};

/// Length of the code in install links (`/install/<code>`).
pub const INSTALL_CODE_LEN: usize = 8;
use argon2::password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash};
use argon2::{Algorithm, Argon2, Params, Version};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Admin sign-ins last 30 days.
pub const ADMIN_SESSION_SECS: u64 = 30 * 86_400;
/// Longest a temporary link may live: 30 days.
pub const MAX_GRANT_MINUTES: u64 = 30 * 24 * 60;
/// How long an administrator may let a person (role User) use their
/// computers at a time, in hours. Without such a window a person sees no
/// computers at all, even signed in.
pub const ACCESS_HOURS: [u64; 4] = [1, 3, 6, 12];
/// What the web admin offers first.
pub const ACCESS_DEFAULT_HOURS: u64 = 12;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    pub id: String,
    /// Name shown in lists (admin can rename).
    pub name: String,
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub target: String,
    /// SHA-256 of the machine secret.
    pub secret_hash: String,
    pub monitors: Vec<MonitorInfo>,
    pub first_seen: u64,
    pub last_seen: u64,
    /// Users (ids, [`Role::User`]) who may reach this computer; administrators
    /// reach every computer. State saved before shared computers existed had
    /// one `owner` instead: it is read into this list.
    #[serde(
        default,
        alias = "owner",
        deserialize_with = "users_or_old_owner",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub users: Vec<String>,
    /// Administrator's notes about this computer (free text).
    #[serde(default)]
    pub notes: String,
    /// Network cards and LAN, from the last time it was online: what
    /// Wake-on-LAN needs once it sleeps (helpers from 0.1.30 on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<crate::wake::WakeInfo>,
    /// Ids of the administrator's tags on this computer ([`Store::tags`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// `users`, or the single `owner` (maybe `null`) older state files have.
fn users_or_old_owner<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<String>),
        One(Option<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::Many(v) => v,
        OneOrMany::One(o) => o.into_iter().collect(),
    })
}

/// Longest notes text for one computer, in characters.
pub const MAX_NOTES: usize = 4000;

/// A label the administrator puts on computers ("Office", "Servers"...),
/// shown in the lists and used to filter them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tag {
    pub id: String,
    pub name: String,
    /// One of the names in [`TAG_COLORS`].
    pub color: String,
}

/// The colours a tag can have: name and RGB. The web admin has the same
/// list (`TAG_COLORS` in `web/admin.js`): keep them in step.
pub const TAG_COLORS: [(&str, [u8; 3]); 10] = [
    ("grey", [139, 141, 152]),
    ("red", [229, 72, 77]),
    ("orange", [247, 107, 21]),
    ("amber", [255, 197, 61]),
    ("green", [48, 164, 108]),
    ("teal", [18, 165, 148]),
    ("blue", [0, 144, 255]),
    ("indigo", [62, 99, 221]),
    ("purple", [142, 78, 198]),
    ("pink", [214, 64, 159]),
];

/// RGB of a tag colour; unknown names (a newer server's) are grey.
pub fn tag_rgb(color: &str) -> [u8; 3] {
    TAG_COLORS
        .iter()
        .find(|(n, _)| *n == color)
        .map_or(TAG_COLORS[0].1, |(_, c)| *c)
}

/// Longest tag name, in characters.
pub const MAX_TAG_NAME: usize = 30;
/// Most tags the administrator can make.
pub const MAX_TAGS: usize = 100;

/// What an account may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Everything the built-in "admin" account can do: every computer,
    /// settings, other accounts.
    Admin,
    /// Only the computers given to them, with as little detail as possible
    /// (for people who are not technical).
    #[default]
    User,
}

impl Role {
    /// "admin" or "user", as the API and `Overview.role` say it.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::User => "user",
        }
    }

    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "admin" => Some(Role::Admin),
            "user" => Some(Role::User),
            _ => None,
        }
    }
}

/// A sign-in account (besides the built-in "admin").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub name: String,
    /// Sign-in name (lowercase).
    pub login: String,
    pub password_hash: String,
    /// Personal install link token: computers installed with it are given to this account.
    pub enroll_token: String,
    pub created: u64,
    /// Accounts saved before roles existed were all users.
    #[serde(default)]
    pub role: Role,
    /// A person (role User) may use their computers until then (unix
    /// seconds; 0 = never let in). Administrators don't need it.
    #[serde(default)]
    pub access_until: u64,
    /// When the person last asked for access (0 = not asking): shown to
    /// administrators until one of them answers.
    #[serde(default)]
    pub access_asked: u64,
}

impl User {
    /// May this account use its computers at `now`? Administrators always.
    pub fn access_open(&self, now: u64) -> bool {
        self.role == Role::Admin || now < self.access_until
    }
}

/// Who is signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    /// An administrator: `None` = the built-in "admin" account, `Some(id)` =
    /// an account with [`Role::Admin`].
    Admin(Option<String>),
    /// An account with [`Role::User`] (id): only the computers given to it.
    User(String),
}

impl Who {
    /// The built-in "admin" account.
    pub const BUILT_IN: Who = Who::Admin(None);

    pub fn is_admin(&self) -> bool {
        matches!(self, Who::Admin(_))
    }

    /// The account's id (`None` = the built-in "admin").
    pub fn account(&self) -> Option<&str> {
        match self {
            Who::Admin(id) => id.as_deref(),
            Who::User(id) => Some(id),
        }
    }

    pub fn role(&self) -> Role {
        if self.is_admin() {
            Role::Admin
        } else {
            Role::User
        }
    }
}

/// A computer's display name: 1-80 characters after trimming, no control characters.
pub fn valid_machine_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && n.chars().count() <= 80 && !n.chars().any(char::is_control)
}

/// Check a sign-in name typed by the admin.
pub fn valid_login(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 40
        && l != "admin"
        && l.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub token: String,
    pub machine_id: String,
    pub label: String,
    pub created: u64,
    pub expires: u64,
    pub view_only: bool,
    pub revoked: bool,
    #[serde(default)]
    pub uses: u32,
}

impl Grant {
    pub fn is_active(&self, now: u64) -> bool {
        !self.revoked && now < self.expires
    }

    pub fn status(&self, now: u64) -> &'static str {
        if self.revoked {
            "withdrawn"
        } else if now >= self.expires {
            "expired"
        } else {
            "active"
        }
    }
}

/// What a host tells the server about itself when registering.
#[derive(Debug, Clone)]
pub struct HostInfo {
    pub hostname: String,
    pub os: String,
    pub version: String,
    pub target: String,
    pub monitors: Vec<MonitorInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    pub admin_hash: String,
    /// Token inside install links. Rotating it invalidates old links.
    pub enroll_token: String,
    /// When `enroll_token` was made (0 = before this was recorded).
    #[serde(default)]
    pub enroll_created: u64,
    #[serde(default)]
    pub machines: BTreeMap<String, Machine>,
    /// token -> grant
    #[serde(default)]
    pub grants: BTreeMap<String, Grant>,
    /// sha256(admin session token) -> expiry
    #[serde(default)]
    pub admin_sessions: BTreeMap<String, u64>,
    /// user id -> person
    #[serde(default)]
    pub users: BTreeMap<String, User>,
    /// sha256(user session token) -> (user id, expiry)
    #[serde(default)]
    pub user_sessions: BTreeMap<String, (String, u64)>,
    /// "Locate" is on: every helper shows its tray icon, and a click on it
    /// highlights that computer in the list.
    #[serde(default)]
    pub locate: bool,
    /// tag id -> tag
    #[serde(default)]
    pub tags: BTreeMap<String, Tag>,
    /// The built-in "admin" sign-in is turned off: Administrator accounts do
    /// its work. `farlink-server set-password` turns it on again.
    #[serde(default)]
    pub admin_off: bool,
    /// The administrators' message for everyone, while it is on
    /// (`crate::announce`), with who confirmed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announcement: Option<ActiveAnnouncement>,
}

/// Limits of a message for everyone (title and text in characters; seconds
/// before OK can be pressed).
pub const ANNOUNCE_TITLE_MAX: usize = 120;
pub const ANNOUNCE_TEXT_MAX: usize = 4000;
pub const ANNOUNCE_READ_MAX: u32 = 60;
/// Seconds before OK, unless the administrator says otherwise.
pub const ANNOUNCE_READ_DEFAULT: u32 = 5;

/// The message for everyone while it is on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveAnnouncement {
    pub message: Announcement,
    /// One per person (signed-in user name), in the order they confirmed.
    #[serde(default)]
    pub confirmed: Vec<Confirmation>,
}

/// Someone pressed OK on the message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmation {
    /// Signed-in user name as the computer reported it ("DOMAIN\\anna").
    pub user: String,
    /// The computer (id) where it happened.
    pub machine: String,
    pub at: u64,
}

/// How people are told apart for confirmations: Windows user names don't
/// care about case.
pub fn person_key(user: &str) -> String {
    user.trim().to_lowercase()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    BadEnrollToken,
    UnknownMachine,
    BadSecret,
    InvalidRequest(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::BadEnrollToken => write!(f, "install link is not valid any more"),
            StoreError::UnknownMachine => write!(f, "machine was removed from the server"),
            StoreError::BadSecret => write!(f, "machine key does not match"),
            StoreError::InvalidRequest(s) => write!(f, "{s}"),
        }
    }
}

/// How expensive one password guess is: Argon2id, 64 MiB of memory, 3 passes
/// (RFC 9106's choice for servers without 2 GiB to spare, one lane). A hash
/// carries its own settings, so older, cheaper ones still work; they are
/// replaced at the next sign-in ([`weak_hash`], [`Store::upgrade_hash`]).
const ARGON2_MEMORY_KIB: u32 = 64 * 1024;
const ARGON2_PASSES: u32 = 3;

fn argon2() -> Argon2<'static> {
    let params = Params::new(ARGON2_MEMORY_KIB, ARGON2_PASSES, 1, None).expect("valid settings");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Made with cheaper settings than [`hash_password`] uses now?
pub fn weak_hash(hash: &str) -> bool {
    PasswordHash::new(hash)
        .ok()
        .and_then(|h| Params::try_from(&h).ok())
        .is_some_and(|p| p.m_cost() < ARGON2_MEMORY_KIB || p.t_cost() < ARGON2_PASSES)
}

pub fn hash_password(pw: &str) -> String {
    argon2()
        .hash_password(pw.as_bytes())
        .map(|h| h.to_string())
        .unwrap_or_default()
}

/// Hash of a random password nobody knows, checked for unknown sign-in names.
fn unknown_user_hash() -> &'static str {
    static HASH: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| hash_password(&random_token(16)));
    &HASH
}

/// Every password set on the server has at least 8 characters.
fn check_password_length(pw: &str) -> Result<(), StoreError> {
    if pw.chars().count() < 8 {
        return Err(StoreError::InvalidRequest(
            "password needs at least 8 characters".into(),
        ));
    }
    Ok(())
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(pw.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

impl Store {
    pub fn new(admin_password: &str, now: u64) -> Store {
        Store {
            admin_hash: hash_password(admin_password),
            enroll_token: random_code(INSTALL_CODE_LEN),
            enroll_created: now,
            ..Default::default()
        }
    }

    /// New password for the built-in "admin" (on the server's command line):
    /// everyone signed in as "admin" is signed out, and a turned-off "admin"
    /// is on again, so nobody can lock themselves out for good.
    pub fn set_password(&mut self, pw: &str) {
        self.admin_hash = hash_password(pw);
        self.admin_sessions.clear();
        self.admin_off = false;
    }

    /// New password for the built-in "admin" from the web page: it is signed
    /// out everywhere except the session `keep` (the admin changing it).
    pub fn change_admin_password(
        &mut self,
        pw: &str,
        keep: Option<&str>,
    ) -> Result<(), StoreError> {
        if self.admin_off {
            return Err(StoreError::InvalidRequest(
                "the built-in admin is turned off".into(),
            ));
        }
        check_password_length(pw)?;
        self.admin_hash = hash_password(pw);
        let keep = keep.map(|t| sha256_hex(t.as_bytes()));
        self.admin_sessions
            .retain(|k, _| keep.as_deref() == Some(k.as_str()));
        Ok(())
    }

    /// Accounts with the Administrator role.
    pub fn admin_accounts(&self) -> usize {
        self.users
            .values()
            .filter(|u| u.role == Role::Admin)
            .count()
    }

    /// Turn the built-in "admin" sign-in off (only while another
    /// administrator exists: someone must be able to sign in) or on again
    /// with a new password. Off signs it out everywhere.
    pub fn set_admin_off(
        &mut self,
        off: bool,
        new_password: Option<&str>,
    ) -> Result<(), StoreError> {
        if off {
            if self.admin_accounts() == 0 {
                return Err(StoreError::InvalidRequest(
                    "add another administrator first: someone must be able to sign in".into(),
                ));
            }
            self.admin_off = true;
            self.admin_sessions.clear();
        } else if self.admin_off {
            let pw = new_password.ok_or(StoreError::InvalidRequest(
                "choose a new password for the built-in admin".into(),
            ))?;
            check_password_length(pw)?;
            self.admin_hash = hash_password(pw);
            self.admin_off = false;
            self.admin_sessions.clear();
        }
        Ok(())
    }

    /// With the built-in "admin" off, the last Administrator account must
    /// stay one: nobody could manage the server otherwise.
    fn keeps_an_administrator(&self, id: &str) -> Result<(), StoreError> {
        let is_admin = self.users.get(id).is_some_and(|u| u.role == Role::Admin);
        if self.admin_off && is_admin && self.admin_accounts() <= 1 {
            return Err(StoreError::InvalidRequest(
                "this is the last administrator: turn the built-in admin on first".into(),
            ));
        }
        Ok(())
    }

    /// Check the password and open an admin session. Returns the session token.
    pub fn login(&mut self, pw: &str, now: u64) -> Option<String> {
        if self.admin_off || !verify_password(pw, &self.admin_hash) {
            return None;
        }
        let token = random_token(24);
        self.admin_sessions
            .insert(sha256_hex(token.as_bytes()), now + ADMIN_SESSION_SECS);
        Some(token)
    }

    pub fn check_admin(&self, token: &str, now: u64) -> bool {
        !self.admin_off
            && !token.is_empty()
            && self
                .admin_sessions
                .get(&sha256_hex(token.as_bytes()))
                .is_some_and(|&exp| now < exp)
    }

    pub fn logout(&mut self, token: &str) {
        let h = sha256_hex(token.as_bytes());
        self.admin_sessions.remove(&h);
        self.user_sessions.remove(&h);
    }

    pub fn rotate_enroll_token(&mut self, now: u64) -> String {
        self.enroll_token = random_code(INSTALL_CODE_LEN);
        self.enroll_created = now;
        self.enroll_token.clone()
    }

    /// Register a host. New hosts need the enrol token; known hosts their
    /// secret. Returns (machine id, secret to keep, display name).
    pub fn register(
        &mut self,
        enroll_token: Option<&str>,
        machine_id: Option<&str>,
        secret: Option<&str>,
        info: HostInfo,
        now: u64,
    ) -> Result<(String, String, String), StoreError> {
        if let (Some(id), Some(secret)) = (machine_id, secret) {
            let m = self
                .machines
                .get_mut(id)
                .ok_or(StoreError::UnknownMachine)?;
            if !constant_time_eq(&m.secret_hash, &sha256_hex(secret.as_bytes())) {
                return Err(StoreError::BadSecret);
            }
            m.hostname = info.hostname;
            m.os = info.os;
            m.version = info.version;
            m.target = info.target;
            m.monitors = info.monitors;
            m.last_seen = now;
            return Ok((m.id.clone(), secret.to_string(), m.name.clone()));
        }
        let token = enroll_token.ok_or(StoreError::BadEnrollToken)?;
        let owner = self.enroll_owner(token).ok_or(StoreError::BadEnrollToken)?;
        let id = random_token(8);
        let secret = random_token(32);
        let name = self.unique_name(&info.hostname);
        self.machines.insert(
            id.clone(),
            Machine {
                id: id.clone(),
                name: name.clone(),
                hostname: info.hostname,
                os: info.os,
                version: info.version,
                target: info.target,
                secret_hash: sha256_hex(secret.as_bytes()),
                monitors: info.monitors,
                first_seen: now,
                last_seen: now,
                users: owner.into_iter().collect(),
                notes: String::new(),
                wake: None,
                tags: Vec::new(),
            },
        );
        Ok((id, secret, name))
    }

    /// Which install link is this? `Some(None)` = the general link,
    /// `Some(Some(user))` = an account's own link, `None` = not valid.
    pub fn enroll_owner(&self, token: &str) -> Option<Option<String>> {
        if token.is_empty() {
            return None;
        }
        if !self.enroll_token.is_empty() && constant_time_eq(token, &self.enroll_token) {
            return Some(None);
        }
        self.users
            .values()
            .find(|u| constant_time_eq(token, &u.enroll_token))
            .map(|u| Some(u.id.clone()))
    }

    // -------------------------------------------------------------- people

    pub fn create_user(
        &mut self,
        name: &str,
        login: &str,
        password: &str,
        role: Role,
        now: u64,
    ) -> Result<User, StoreError> {
        let name = name.trim();
        let login = login.trim().to_lowercase();
        if name.is_empty() || name.len() > 80 {
            return Err(StoreError::InvalidRequest(
                "name must be 1-80 characters".into(),
            ));
        }
        if !valid_login(&login) {
            return Err(StoreError::InvalidRequest(
                "sign-in name: lowercase letters, digits, . _ - (not 'admin')".into(),
            ));
        }
        if self.users.values().any(|u| u.login == login) {
            return Err(StoreError::InvalidRequest(format!(
                "sign-in name '{login}' is already used"
            )));
        }
        check_password_length(password)?;
        let u = User {
            id: random_token(8),
            name: name.to_string(),
            login,
            password_hash: hash_password(password),
            enroll_token: random_code(INSTALL_CODE_LEN),
            created: now,
            role,
            access_until: 0,
            access_asked: 0,
        };
        self.users.insert(u.id.clone(), u.clone());
        Ok(u)
    }

    /// Change an account's password: it is signed out everywhere, except
    /// for the session `keep` (someone changing their own password).
    pub fn set_user_password(
        &mut self,
        id: &str,
        password: &str,
        keep: Option<&str>,
    ) -> Result<(), StoreError> {
        check_password_length(password)?;
        let u = self
            .users
            .get_mut(id)
            .ok_or(StoreError::InvalidRequest("no such person".into()))?;
        u.password_hash = hash_password(password);
        let keep = keep.map(|t| sha256_hex(t.as_bytes()));
        self.user_sessions
            .retain(|k, (uid, _)| uid != id || keep.as_deref() == Some(k.as_str()));
        Ok(())
    }

    /// Make an account an administrator or a user. Their sign-ins stay: the
    /// role is looked up on every request ([`Store::who`]).
    pub fn set_user_role(&mut self, id: &str, role: Role) -> Result<(), StoreError> {
        if role != Role::Admin {
            self.keeps_an_administrator(id)?;
        }
        self.users
            .get_mut(id)
            .ok_or(StoreError::InvalidRequest("no such person".into()))?
            .role = role;
        Ok(())
    }

    /// Let a person (role User) use their computers for `hours` (one of
    /// [`ACCESS_HOURS`]) from `now`, or take it away (`hours` = 0; also
    /// how a request is turned down). Answers the request either way.
    /// Returns until when (0 = no access).
    pub fn set_user_access(&mut self, id: &str, hours: u64, now: u64) -> Result<u64, StoreError> {
        if hours != 0 && !ACCESS_HOURS.contains(&hours) {
            return Err(StoreError::InvalidRequest(format!(
                "access can be given for {} hours",
                ACCESS_HOURS.map(|h| h.to_string()).join(", ")
            )));
        }
        let u = self
            .users
            .get_mut(id)
            .ok_or(StoreError::InvalidRequest("no such person".into()))?;
        if u.role != Role::User {
            return Err(StoreError::InvalidRequest(
                "administrators always have access".into(),
            ));
        }
        u.access_until = if hours == 0 { 0 } else { now + hours * 3600 };
        u.access_asked = 0;
        Ok(u.access_until)
    }

    /// A person asks the administrators for access. Asking again while a
    /// request waits keeps the first time.
    pub fn ask_access(&mut self, id: &str, now: u64) -> Result<(), StoreError> {
        let u = self
            .users
            .get_mut(id)
            .ok_or(StoreError::InvalidRequest("no such person".into()))?;
        if u.role != Role::User {
            return Err(StoreError::InvalidRequest(
                "administrators always have access".into(),
            ));
        }
        if u.access_asked == 0 {
            u.access_asked = now;
        }
        Ok(())
    }

    /// May this account use its computers at `now` (see [`User::access_open`])?
    pub fn access_open(&self, id: &str, now: u64) -> bool {
        self.users.get(id).is_some_and(|u| u.access_open(now))
    }

    /// Remove an account: computers stay, their sign-ins end.
    pub fn delete_user(&mut self, id: &str) -> Result<(), StoreError> {
        self.keeps_an_administrator(id)?;
        self.users
            .remove(id)
            .ok_or(StoreError::InvalidRequest("no such person".into()))?;
        for m in self.machines.values_mut() {
            m.users.retain(|u| u != id);
        }
        self.user_sessions.retain(|_, (uid, _)| uid != id);
        Ok(())
    }

    /// Ids of the computers given to an account, sorted by computer name.
    pub fn machines_of(&self, user: &str) -> Vec<String> {
        let mut ms: Vec<&Machine> = self
            .machines
            .values()
            .filter(|m| m.users.iter().any(|u| u == user))
            .collect();
        ms.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(a.id.cmp(&b.id))
        });
        ms.into_iter().map(|m| m.id.clone()).collect()
    }

    /// Give an account exactly these computers (all must exist).
    pub fn set_user_machines(&mut self, user: &str, machines: &[String]) -> Result<(), StoreError> {
        if !self.users.contains_key(user) {
            return Err(StoreError::InvalidRequest("no such person".into()));
        }
        if machines.iter().any(|m| !self.machines.contains_key(m)) {
            return Err(StoreError::UnknownMachine);
        }
        for m in self.machines.values_mut() {
            let given = machines.contains(&m.id);
            let has = m.users.iter().any(|u| u == user);
            if given && !has {
                m.users.push(user.to_string());
            } else if !given && has {
                m.users.retain(|u| u != user);
            }
        }
        Ok(())
    }

    /// Let exactly these accounts reach a computer (each listed once, all
    /// must exist); `[]` = administrators only.
    pub fn set_machine_users(&mut self, machine: &str, users: &[String]) -> Result<(), StoreError> {
        if users.iter().any(|u| !self.users.contains_key(u)) {
            return Err(StoreError::InvalidRequest("no such person".into()));
        }
        let m = self
            .machines
            .get_mut(machine)
            .ok_or(StoreError::UnknownMachine)?;
        m.users.clear();
        for u in users {
            if !m.users.contains(u) {
                m.users.push(u.clone());
            }
        }
        Ok(())
    }

    /// Sign in as the built-in admin (empty name or "admin") or as an account.
    pub fn login_as(&mut self, login: &str, pw: &str, now: u64) -> Option<(String, Who, String)> {
        let (hash, who, name) = self.credentials(login);
        if !verify_password(pw, &hash) {
            return None;
        }
        let who = who?;
        let token = self.start_session(&who, now)?;
        Some((token, who, name))
    }

    /// The password hash to check for a sign-in name, and whose it is. An
    /// unknown name gets a stand-in hash (so checking it takes just as long
    /// and nobody can tell which names exist) and no `Who`.
    pub fn credentials(&self, login: &str) -> (String, Option<Who>, String) {
        let login = login.trim().to_lowercase();
        if login.is_empty() || login == "admin" {
            if self.admin_off {
                return (unknown_user_hash().to_string(), None, String::new());
            }
            return (
                self.admin_hash.clone(),
                Some(Who::BUILT_IN),
                "Administrator".to_string(),
            );
        }
        match self.users.values().find(|u| u.login == login) {
            Some(u) => (
                u.password_hash.clone(),
                Some(self.who_is(u)),
                u.name.clone(),
            ),
            None => (unknown_user_hash().to_string(), None, String::new()),
        }
    }

    /// Replace `old`, the hash the password was just checked against, by `new`
    /// (same password, stronger settings). Nothing happens when the password
    /// was changed in the meantime.
    pub fn upgrade_hash(&mut self, who: &Who, old: &str, new: String) {
        let hash = match who.account() {
            None => Some(&mut self.admin_hash),
            Some(id) => self.users.get_mut(id).map(|u| &mut u.password_hash),
        };
        if let Some(h) = hash.filter(|h| !new.is_empty() && h.as_str() == old) {
            *h = new;
        }
    }

    /// Open a sign-in session after the password was checked. `None` when
    /// the person was removed in the meantime.
    pub fn start_session(&mut self, who: &Who, now: u64) -> Option<String> {
        let token = random_token(24);
        let key = sha256_hex(token.as_bytes());
        match who {
            Who::Admin(None) => {
                if self.admin_off {
                    return None;
                }
                self.admin_sessions.insert(key, now + ADMIN_SESSION_SECS);
            }
            Who::Admin(Some(id)) | Who::User(id) => {
                if !self.users.contains_key(id) {
                    return None;
                }
                self.user_sessions
                    .insert(key, (id.clone(), now + ADMIN_SESSION_SECS));
            }
        }
        Some(token)
    }

    /// Who does this session token belong to?
    pub fn who(&self, token: &str, now: u64) -> Option<Who> {
        if token.is_empty() {
            return None;
        }
        if self.check_admin(token, now) {
            return Some(Who::BUILT_IN);
        }
        let (uid, exp) = self.user_sessions.get(&sha256_hex(token.as_bytes()))?;
        // The role as it is now: a change counts at once.
        let u = self.users.get(uid).filter(|_| now < *exp)?;
        Some(self.who_is(u))
    }

    /// An account as a [`Who`], by its role.
    fn who_is(&self, u: &User) -> Who {
        match u.role {
            Role::Admin => Who::Admin(Some(u.id.clone())),
            Role::User => Who::User(u.id.clone()),
        }
    }

    /// May `who` see and control this computer at `now`? A person only
    /// their own computers, and only while an administrator lets them
    /// ([`Store::set_user_access`]).
    pub fn can_access(&self, who: &Who, machine_id: &str, now: u64) -> bool {
        match who {
            Who::Admin(_) => self.machines.contains_key(machine_id),
            Who::User(uid) => {
                self.access_open(uid, now)
                    && self
                        .machines
                        .get(machine_id)
                        .is_some_and(|m| m.users.iter().any(|u| u == uid))
            }
        }
    }

    pub fn display_name(&self, who: &Who) -> String {
        match who {
            Who::Admin(None) => "Administrator".into(),
            Who::Admin(Some(uid)) | Who::User(uid) => self
                .users
                .get(uid)
                .map(|u| u.name.clone())
                .unwrap_or_default(),
        }
    }

    fn unique_name(&self, base: &str) -> String {
        let base = if base.trim().is_empty() {
            "computer"
        } else {
            base.trim()
        };
        let taken = |n: &str| self.machines.values().any(|m| m.name == n);
        if !taken(base) {
            return base.to_string();
        }
        (2..)
            .map(|i| format!("{base} ({i})"))
            .find(|n| !taken(n))
            .unwrap()
    }

    pub fn rename_machine(&mut self, id: &str, name: &str) -> Result<(), StoreError> {
        let name = name.trim();
        if !valid_machine_name(name) {
            return Err(StoreError::InvalidRequest(
                "name must be 1-80 characters".into(),
            ));
        }
        self.machines
            .get_mut(id)
            .ok_or(StoreError::UnknownMachine)?
            .name = name.to_string();
        Ok(())
    }

    /// Replace the administrator's notes about a computer.
    pub fn set_notes(&mut self, id: &str, notes: &str) -> Result<(), StoreError> {
        let notes = notes.trim_end().replace("\r\n", "\n");
        if notes.chars().count() > MAX_NOTES {
            return Err(StoreError::InvalidRequest(format!(
                "notes can be at most {MAX_NOTES} characters"
            )));
        }
        self.machines
            .get_mut(id)
            .ok_or(StoreError::UnknownMachine)?
            .notes = notes;
        Ok(())
    }

    /// Starts showing a new message to everyone (replacing any before it:
    /// a new id, so people confirm again).
    pub fn set_announcement(
        &mut self,
        title: &str,
        text: &str,
        read_secs: u32,
        now: u64,
    ) -> Result<Announcement, StoreError> {
        let (title, text) = (title.trim(), text.trim());
        let bad = |s: &str| Err(StoreError::InvalidRequest(s.into()));
        if title.is_empty() {
            return bad("the message needs a title");
        }
        if title.chars().count() > ANNOUNCE_TITLE_MAX {
            return bad("the title is too long");
        }
        if text.chars().count() > ANNOUNCE_TEXT_MAX {
            return bad("the message is too long");
        }
        if read_secs > ANNOUNCE_READ_MAX {
            return bad("people should not wait more than a minute");
        }
        let message = Announcement {
            id: random_token(8),
            title: title.into(),
            text: text.into(),
            read_secs,
            created: now,
        };
        self.announcement = Some(ActiveAnnouncement {
            message: message.clone(),
            confirmed: Vec::new(),
        });
        Ok(message)
    }

    /// Stops showing the message; the one that was on, if any.
    pub fn clear_announcement(&mut self) -> Option<ActiveAnnouncement> {
        self.announcement.take()
    }

    /// `user` pressed OK on message `id` at `machine`: true when that is new
    /// (an older message, an unknown person or a second OK changes nothing).
    pub fn confirm_announcement(&mut self, id: &str, user: &str, machine: &str, now: u64) -> bool {
        let key = person_key(user);
        let Some(a) = self.announcement.as_mut().filter(|a| a.message.id == id) else {
            return false;
        };
        if key.is_empty() || a.confirmed.iter().any(|c| person_key(&c.user) == key) {
            return false;
        }
        a.confirmed.push(Confirmation {
            user: user.trim().into(),
            machine: machine.into(),
            at: now,
        });
        true
    }

    /// What every helper is told: the message and who confirmed it.
    pub fn announce_msg(&self) -> AgentMsg {
        match &self.announcement {
            Some(a) => AgentMsg::Announce {
                message: Some(a.message.clone()),
                confirmed: a.confirmed.iter().map(|c| person_key(&c.user)).collect(),
            },
            None => AgentMsg::Announce {
                message: None,
                confirmed: Vec::new(),
            },
        }
    }

    /// Every tag, sorted by name.
    pub fn sorted_tags(&self) -> Vec<Tag> {
        let mut t: Vec<Tag> = self.tags.values().cloned().collect();
        t.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(a.id.cmp(&b.id))
        });
        t
    }

    /// The trimmed name and colour of a tag, if both are allowed and no
    /// other tag (`except`) has that name already.
    fn check_tag(
        &self,
        name: &str,
        color: &str,
        except: Option<&str>,
    ) -> Result<String, StoreError> {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > MAX_TAG_NAME
            || name.chars().any(char::is_control)
        {
            return Err(StoreError::InvalidRequest(format!(
                "a tag name must be 1-{MAX_TAG_NAME} characters"
            )));
        }
        if !TAG_COLORS.iter().any(|(n, _)| *n == color) {
            return Err(StoreError::InvalidRequest("unknown tag colour".into()));
        }
        let lower = name.to_lowercase();
        if self
            .tags
            .values()
            .any(|t| Some(t.id.as_str()) != except && t.name.to_lowercase() == lower)
        {
            return Err(StoreError::InvalidRequest(format!(
                "there is a tag \"{name}\" already"
            )));
        }
        Ok(name.to_string())
    }

    /// Make a new tag (on no computer yet).
    pub fn create_tag(&mut self, name: &str, color: &str) -> Result<Tag, StoreError> {
        let name = self.check_tag(name, color, None)?;
        if self.tags.len() >= MAX_TAGS {
            return Err(StoreError::InvalidRequest(format!(
                "there can be at most {MAX_TAGS} tags"
            )));
        }
        let tag = Tag {
            id: random_token(6),
            name,
            color: color.to_string(),
        };
        self.tags.insert(tag.id.clone(), tag.clone());
        Ok(tag)
    }

    /// Rename a tag or change its colour.
    pub fn edit_tag(&mut self, id: &str, name: &str, color: &str) -> Result<(), StoreError> {
        if !self.tags.contains_key(id) {
            return Err(StoreError::InvalidRequest("that tag was removed".into()));
        }
        let name = self.check_tag(name, color, Some(id))?;
        let t = self.tags.get_mut(id).unwrap();
        t.name = name;
        t.color = color.to_string();
        Ok(())
    }

    /// Remove a tag, and take it off every computer.
    pub fn delete_tag(&mut self, id: &str) -> Result<(), StoreError> {
        if self.tags.remove(id).is_none() {
            return Err(StoreError::InvalidRequest("that tag was removed".into()));
        }
        for m in self.machines.values_mut() {
            m.tags.retain(|t| t != id);
        }
        Ok(())
    }

    /// Replace the tags of a computer (each listed once, all must exist).
    pub fn set_machine_tags(&mut self, id: &str, tags: &[String]) -> Result<(), StoreError> {
        if let Some(t) = tags.iter().find(|t| !self.tags.contains_key(*t)) {
            return Err(StoreError::InvalidRequest(format!("unknown tag {t}")));
        }
        let m = self
            .machines
            .get_mut(id)
            .ok_or(StoreError::UnknownMachine)?;
        m.tags.clear();
        for t in tags {
            if !m.tags.contains(t) {
                m.tags.push(t.clone());
            }
        }
        Ok(())
    }

    /// Remove a machine and withdraw all its links. Returns withdrawn tokens.
    pub fn remove_machine(&mut self, id: &str) -> Result<Vec<String>, StoreError> {
        self.machines.remove(id).ok_or(StoreError::UnknownMachine)?;
        let mut withdrawn = Vec::new();
        for g in self.grants.values_mut().filter(|g| g.machine_id == id) {
            g.revoked = true;
            withdrawn.push(g.token.clone());
        }
        Ok(withdrawn)
    }

    pub fn create_grant(
        &mut self,
        machine_id: &str,
        minutes: u64,
        view_only: bool,
        label: &str,
        now: u64,
    ) -> Result<Grant, StoreError> {
        if !self.machines.contains_key(machine_id) {
            return Err(StoreError::UnknownMachine);
        }
        if minutes == 0 || minutes > MAX_GRANT_MINUTES {
            return Err(StoreError::InvalidRequest(
                "duration must be 1 minute to 30 days".into(),
            ));
        }
        let g = Grant {
            token: random_token(20),
            machine_id: machine_id.to_string(),
            label: label.trim().chars().take(80).collect(),
            created: now,
            expires: now + minutes * 60,
            view_only,
            revoked: false,
            uses: 0,
        };
        self.grants.insert(g.token.clone(), g.clone());
        Ok(g)
    }

    /// Withdraw a link. Returns true if it existed and was active.
    pub fn revoke(&mut self, token: &str) -> bool {
        match self.grants.get_mut(token) {
            Some(g) if !g.revoked => {
                g.revoked = true;
                true
            }
            _ => false,
        }
    }

    pub fn active_grant(&self, token: &str, now: u64) -> Option<&Grant> {
        self.grants.get(token).filter(|g| g.is_active(now))
    }

    /// Delete links that ended more than a week ago, and old admin sessions.
    pub fn prune(&mut self, now: u64) -> usize {
        let before = self.grants.len();
        self.grants.retain(|_, g| {
            let ended = if g.revoked {
                g.created.max(g.expires.min(now))
            } else {
                g.expires
            };
            now < ended + 7 * 86_400
        });
        self.admin_sessions.retain(|_, exp| now < *exp);
        self.user_sessions.retain(|_, (_, exp)| now < *exp);
        before - self.grants.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str) -> HostInfo {
        HostInfo {
            hostname: name.into(),
            os: "Windows".into(),
            version: "0.1.0".into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: vec![],
        }
    }

    #[test]
    fn old_password_hashes_work_and_are_made_stronger() {
        // As made before the settings were raised (argon2's own defaults).
        let old = Argon2::default()
            .hash_password(b"long-enough-1")
            .unwrap()
            .to_string();
        assert!(old.contains("m=19456,t=2,p=1"), "{old}");
        assert!(weak_hash(&old) && verify_password("long-enough-1", &old));
        let new = hash_password("long-enough-1");
        assert!(new.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"), "{new}");
        assert!(!weak_hash(&new) && verify_password("long-enough-1", &new));
        assert!(!verify_password("long-enough-2", &new));

        let mut s = Store::new("admin-pass-1", 1);
        s.admin_hash = old.clone();
        s.upgrade_hash(&Who::BUILT_IN, "changed meanwhile", new.clone());
        assert_eq!(s.admin_hash, old, "not the hash that was checked");
        s.upgrade_hash(&Who::BUILT_IN, &old, String::new());
        assert_eq!(s.admin_hash, old, "never an empty hash");
        s.upgrade_hash(&Who::BUILT_IN, &old, new.clone());
        assert_eq!(s.admin_hash, new);
    }

    #[test]
    fn a_message_for_everyone_is_confirmed_once_per_person() {
        let mut s = Store::default();
        assert_eq!(
            s.announce_msg(),
            AgentMsg::Announce {
                message: None,
                confirmed: vec![]
            }
        );
        assert!(s.set_announcement("  ", "text", 5, 1).is_err(), "no title");
        assert!(
            s.set_announcement("t", "x", ANNOUNCE_READ_MAX + 1, 1)
                .is_err()
        );
        assert!(
            s.set_announcement(&"t".repeat(ANNOUNCE_TITLE_MAX + 1), "", 5, 1)
                .is_err()
        );
        let m = s
            .set_announcement(" Maintenance ", " Tonight at 8 ", 5, 100)
            .unwrap();
        assert_eq!(
            (m.title.as_str(), m.text.as_str(), m.read_secs, m.created),
            ("Maintenance", "Tonight at 8", 5, 100)
        );

        assert!(s.confirm_announcement(&m.id, "OFFICE\\Anna", "pc1", 110));
        assert!(
            !s.confirm_announcement(&m.id, "office\\anna", "pc2", 120),
            "same person, other computer"
        );
        assert!(
            !s.confirm_announcement("old", "bob", "pc2", 120),
            "another message"
        );
        assert!(
            !s.confirm_announcement(&m.id, " ", "pc2", 120),
            "nobody signed in"
        );
        assert!(s.confirm_announcement(&m.id, "bob", "pc2", 130));
        assert_eq!(
            s.announce_msg(),
            AgentMsg::Announce {
                message: Some(m.clone()),
                confirmed: vec!["office\\anna".into(), "bob".into()]
            }
        );
        let a = s.announcement.as_ref().unwrap();
        assert_eq!(
            (
                a.confirmed[0].user.as_str(),
                a.confirmed[0].machine.as_str()
            ),
            ("OFFICE\\Anna", "pc1")
        );

        // A new message: everyone confirms again.
        let m2 = s.set_announcement("Done", "", 0, 200).unwrap();
        assert_ne!(m2.id, m.id);
        assert!(s.announcement.as_ref().unwrap().confirmed.is_empty());
        assert!(s.confirm_announcement(&m2.id, "anna", "pc1", 210));
        assert_eq!(s.clear_announcement().unwrap().message, m2);
        assert!(!s.confirm_announcement(&m2.id, "bob", "pc1", 220), "off");
        assert_eq!(
            s.announce_msg(),
            AgentMsg::Announce {
                message: None,
                confirmed: vec![]
            }
        );
    }

    #[test]
    fn locate_is_off_in_state_saved_before_it_existed() {
        let old = serde_json::json!({"admin_hash": "x", "enroll_token": "t"});
        let s: Store = serde_json::from_value(old).unwrap();
        assert!(!s.locate);
    }

    #[test]
    fn password_login_and_sessions() {
        let mut s = Store::new("correct horse", 0);
        assert!(s.login("wrong", 0).is_none());
        let t = s.login("correct horse", 100).unwrap();
        assert!(s.check_admin(&t, 200));
        assert!(!s.check_admin(&t, 100 + ADMIN_SESSION_SECS));
        assert!(!s.check_admin("", 200));
        s.logout(&t);
        assert!(!s.check_admin(&t, 200));
        let t2 = s.login("correct horse", 0).unwrap();
        s.set_password("new");
        assert!(
            !s.check_admin(&t2, 1),
            "changing password signs everyone out"
        );
        assert!(s.login("new", 0).is_some());
    }

    #[test]
    fn admin_password_changed_from_the_web_keeps_that_sign_in_only() {
        let mut s = Store::new("first-pass", 0);
        let mine = s.login("first-pass", 0).unwrap();
        let other = s.login("first-pass", 0).unwrap();
        assert!(s.change_admin_password("short", Some(&mine)).is_err());
        s.change_admin_password("second-pass", Some(&mine)).unwrap();
        assert!(
            s.check_admin(&mine, 1),
            "the one changing it stays signed in"
        );
        assert!(!s.check_admin(&other, 1), "every other admin sign-in ends");
        assert!(s.login_as("admin", "first-pass", 1).is_none());
        assert!(s.login_as("admin", "second-pass", 1).is_some());
    }

    #[test]
    fn the_built_in_admin_turns_off_only_with_another_administrator() {
        let mut s = Store::new("admin-pass", 0);
        let atok = s.login("admin-pass", 0).unwrap();
        let err = s.set_admin_off(true, None).unwrap_err();
        assert!(err.to_string().contains("another administrator"), "{err}");
        let person = s
            .create_user("Anna", "anna", "anna-pass", Role::User, 0)
            .unwrap();
        assert!(
            s.set_admin_off(true, None).is_err(),
            "a user is not an administrator"
        );
        assert!(!s.admin_off);

        let me = s
            .create_user("Artem", "artem", "artem-pass", Role::Admin, 0)
            .unwrap();
        s.set_admin_off(true, None).unwrap();
        assert!(s.admin_off);
        assert!(!s.check_admin(&atok, 1), "its sign-ins end");
        assert_eq!(s.who(&atok, 1), None);
        assert!(s.login("admin-pass", 1).is_none());
        assert!(s.login_as("admin", "admin-pass", 1).is_none());
        assert!(s.login_as("", "admin-pass", 1).is_none());
        assert_eq!(s.credentials("admin").1, None, "looks like an unknown name");
        assert!(s.start_session(&Who::BUILT_IN, 1).is_none());
        assert!(s.change_admin_password("another-pass", None).is_err());
        let (mtok, who, _) = s.login_as("artem", "artem-pass", 1).unwrap();
        assert_eq!(s.who(&mtok, 1), Some(who));

        // The last administrator stays one while "admin" is off.
        assert!(s.set_user_role(&me.id, Role::User).is_err());
        assert!(s.delete_user(&me.id).is_err());
        assert!(s.set_user_role(&person.id, Role::Admin).is_ok());
        s.set_user_role(&me.id, Role::User).unwrap();
        assert!(
            s.delete_user(&person.id).is_err(),
            "now Anna is the last one"
        );
        s.set_user_role(&me.id, Role::Admin).unwrap();
        s.delete_user(&person.id).unwrap();

        // On again: only with a new password.
        assert!(s.set_admin_off(false, None).is_err());
        assert!(s.set_admin_off(false, Some("short")).is_err());
        assert!(s.admin_off);
        s.set_admin_off(false, Some("fresh-admin-pass")).unwrap();
        assert!(!s.admin_off);
        assert!(
            s.login_as("admin", "admin-pass", 1).is_none(),
            "the old password is gone"
        );
        assert!(s.login_as("admin", "fresh-admin-pass", 1).is_some());
        s.set_user_role(&me.id, Role::User).unwrap();
        assert!(
            s.set_admin_off(false, Some("whatever-pass")).is_ok(),
            "already on: nothing changes"
        );
        assert!(s.login_as("admin", "fresh-admin-pass", 1).is_some());
    }

    #[test]
    fn set_password_on_the_server_turns_the_built_in_admin_on_again() {
        let mut s = Store::new("admin-pass", 0);
        s.create_user("Artem", "artem", "artem-pass", Role::Admin, 0)
            .unwrap();
        s.set_admin_off(true, None).unwrap();
        s.set_password("rescue-pass");
        assert!(!s.admin_off);
        assert!(s.login_as("admin", "rescue-pass", 1).is_some());
    }

    #[test]
    fn admin_is_on_in_state_saved_before_it_could_be_turned_off() {
        let old = serde_json::json!({"admin_hash": "x", "enroll_token": "t"});
        let s: Store = serde_json::from_value(old).unwrap();
        assert!(!s.admin_off);
    }

    #[test]
    fn tags_are_made_put_on_computers_and_removed_everywhere() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        let (pc, _, _) = s.register(Some(&tok), None, None, info("pc"), 0).unwrap();
        let office = s.create_tag("  Office ", "blue").unwrap();
        assert_eq!(office.name, "Office");
        assert!(
            s.create_tag("office", "red").is_err(),
            "names are unique, any case"
        );
        assert!(s.create_tag("x", "beige").is_err(), "only the palette");
        assert!(s.create_tag("", "red").is_err());
        assert!(s.create_tag(&"x".repeat(MAX_TAG_NAME + 1), "red").is_err());
        let servers = s.create_tag("Servers", "red").unwrap();
        assert_eq!(
            s.sorted_tags()
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["Office", "Servers"]
        );
        s.set_machine_tags(
            &pc,
            &[servers.id.clone(), office.id.clone(), servers.id.clone()],
        )
        .unwrap();
        assert_eq!(
            s.machines[&pc].tags,
            [servers.id.clone(), office.id.clone()],
            "each once"
        );
        assert!(s.set_machine_tags(&pc, &["nope".into()]).is_err());
        assert!(s.set_machine_tags("nope", &[]).is_err());
        assert!(
            s.edit_tag(&office.id, "Servers", "blue").is_err(),
            "taken by the other tag"
        );
        s.edit_tag(&office.id, "Front office", "green").unwrap();
        assert_eq!(s.tags[&office.id].color, "green");
        s.edit_tag(&office.id, "front OFFICE", "green").unwrap();
        s.delete_tag(&servers.id).unwrap();
        assert_eq!(s.machines[&pc].tags, [office.id.clone()]);
        assert!(s.delete_tag(&servers.id).is_err());
        assert_eq!(tag_rgb("from-a-newer-server"), TAG_COLORS[0].1);
    }

    #[test]
    fn enrolment_then_reconnect_with_secret() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        assert_eq!(
            s.register(Some("nope"), None, None, info("pc"), 0),
            Err(StoreError::BadEnrollToken)
        );
        let (id, secret, name) = s.register(Some(&tok), None, None, info("pc"), 10).unwrap();
        assert_eq!(name, "pc");
        assert!(s.set_notes(&id, "Reception\r\n").is_ok());
        assert_eq!(s.machines[&id].notes, "Reception");
        assert!(s.set_notes(&id, &"x".repeat(MAX_NOTES + 1)).is_err());
        assert!(s.set_notes("nope", "x").is_err());
        let (id2, _, _) = s
            .register(None, Some(&id), Some(&secret), info("pc-renamed"), 20)
            .unwrap();
        assert_eq!(id, id2);
        assert_eq!(s.machines[&id].hostname, "pc-renamed");
        assert_eq!(s.machines[&id].last_seen, 20);
        assert_eq!(
            s.register(None, Some(&id), Some("bad"), info("pc"), 30),
            Err(StoreError::BadSecret)
        );
        assert_eq!(
            s.register(None, Some("ghost"), Some(&secret), info("pc"), 30),
            Err(StoreError::UnknownMachine)
        );
        // Second machine with the same hostname gets a distinct name.
        let (_, _, n2) = s.register(Some(&tok), None, None, info("pc"), 40).unwrap();
        assert_eq!(n2, "pc (2)");
        // Rotated token stops old install links.
        s.rotate_enroll_token(70);
        assert_eq!(s.enroll_created, 70);
        assert_eq!(
            s.register(Some(&tok), None, None, info("x"), 50),
            Err(StoreError::BadEnrollToken)
        );
    }

    #[test]
    fn grants_expire_and_can_be_withdrawn() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        let (id, _, _) = s.register(Some(&tok), None, None, info("srv"), 0).unwrap();
        assert_eq!(
            s.create_grant("ghost", 10, true, "", 0),
            Err(StoreError::UnknownMachine)
        );
        assert!(s.create_grant(&id, 0, true, "", 0).is_err());
        let g = s
            .create_grant(&id, 60, true, "  Support for Ana  ", 1000)
            .unwrap();
        assert_eq!(g.label, "Support for Ana");
        assert_eq!(g.expires, 1000 + 3600);
        assert!(s.active_grant(&g.token, 1000).is_some());
        assert!(s.active_grant(&g.token, 1000 + 3600).is_none(), "expired");
        assert_eq!(s.grants[&g.token].status(5000), "expired");

        let g2 = s.create_grant(&id, 60, false, "", 1000).unwrap();
        assert!(s.revoke(&g2.token));
        assert!(!s.revoke(&g2.token), "already withdrawn");
        assert!(s.active_grant(&g2.token, 1001).is_none());
        assert_eq!(s.grants[&g2.token].status(1001), "withdrawn");
    }

    #[test]
    fn removing_machine_withdraws_its_links() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        let (id, _, _) = s.register(Some(&tok), None, None, info("a"), 0).unwrap();
        let g = s.create_grant(&id, 60, false, "", 0).unwrap();
        assert_eq!(s.remove_machine(&id).unwrap(), vec![g.token.clone()]);
        assert!(s.active_grant(&g.token, 1).is_none());
        assert_eq!(s.remove_machine(&id), Err(StoreError::UnknownMachine));
    }

    #[test]
    fn prune_drops_old_links() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        let (id, _, _) = s.register(Some(&tok), None, None, info("a"), 0).unwrap();
        let old = s.create_grant(&id, 1, false, "", 0).unwrap();
        let fresh = s.create_grant(&id, 60 * 24 * 20, false, "", 0).unwrap();
        assert_eq!(s.prune(8 * 86_400), 1);
        assert!(!s.grants.contains_key(&old.token));
        assert!(s.grants.contains_key(&fresh.token));
    }

    #[test]
    fn personal_install_link_gives_computer_to_that_person_only() {
        let mut s = Store::new("admin-pw", 0);
        let anna = s
            .create_user("Anna", "Anna", "anna-secret", Role::User, 0)
            .unwrap();
        assert_eq!(anna.login, "anna");
        assert!(
            s.create_user("Other Anna", "anna", "12345678", Role::User, 0)
                .is_err(),
            "sign-in names are unique"
        );
        assert!(
            s.create_user("X", "admin", "12345678", Role::Admin, 0)
                .is_err()
        );
        assert!(s.create_user("X", "x", "short", Role::User, 0).is_err());

        let general = s.enroll_token.clone();
        let (pc_anna, _, _) = s
            .register(Some(&anna.enroll_token), None, None, info("ANNA-PC"), 0)
            .unwrap();
        let (pc_office, _, _) = s
            .register(Some(&general), None, None, info("OFFICE"), 0)
            .unwrap();
        assert_eq!(s.machines[&pc_anna].users, [anna.id.clone()]);
        assert!(s.machines[&pc_office].users.is_empty());

        assert!(s.login_as("anna", "wrong", 0).is_none());
        let (tok, who, name) = s.login_as(" Anna ", "anna-secret", 0).unwrap();
        assert_eq!(name, "Anna");
        assert_eq!(s.who(&tok, 1), Some(who.clone()));
        assert!(!s.check_admin(&tok, 1), "a person is never an admin");
        s.set_user_access(&anna.id, 12, 0).unwrap();
        assert!(s.can_access(&who, &pc_anna, 1));
        assert!(!s.can_access(&who, &pc_office, 1));
        assert!(s.can_access(&Who::BUILT_IN, &pc_office, 1));

        // Admin gives the office PC to Anna too, then removes Anna.
        s.set_machine_users(&pc_office, &[anna.id.clone()]).unwrap();
        assert!(s.can_access(&who, &pc_office, 1));
        s.delete_user(&anna.id).unwrap();
        assert_eq!(s.who(&tok, 1), None, "her sign-in ends");
        assert!(
            s.machines[&pc_anna].users.is_empty(),
            "computers stay, admin-only"
        );
        assert!(
            s.enroll_owner(&anna.enroll_token).is_none(),
            "her install link stops working"
        );

        assert!(s.login_as("nobody", "anna-secret", 0).is_none());
        let (_, unknown, _) = s.credentials("nobody");
        assert_eq!(unknown, None, "unknown names are never signed in");
        assert!(
            s.start_session(&Who::User(anna.id.clone()), 0).is_none(),
            "removed people get no session"
        );

        let (atok, awho, _) = s.login_as("", "admin-pw", 0).unwrap();
        assert_eq!(awho, Who::BUILT_IN);
        assert_eq!(s.who(&atok, 1), Some(Who::BUILT_IN));
    }

    #[test]
    fn administrator_accounts_reach_everything_and_roles_count_at_once() {
        let mut s = Store::new("admin-pw", 0);
        let tok = s.enroll_token.clone();
        let (pc, _, _) = s.register(Some(&tok), None, None, info("PC"), 0).unwrap();
        let bro = s
            .create_user("Brother", "bro", "bro-secret", Role::Admin, 0)
            .unwrap();
        let (t, who, name) = s.login_as("bro", "bro-secret", 0).unwrap();
        assert_eq!(
            (who.clone(), name.as_str()),
            (Who::Admin(Some(bro.id.clone())), "Brother")
        );
        assert!(who.is_admin() && who.role() == Role::Admin);
        assert_eq!(who.account(), Some(bro.id.as_str()));
        assert_eq!(Who::BUILT_IN.account(), None);
        assert!(
            s.can_access(&who, &pc, 1),
            "administrators reach every computer"
        );
        assert_eq!(s.display_name(&who), "Brother");
        assert!(!s.check_admin(&t, 1), "not the built-in admin's session");

        // Made a user: the same sign-in is a user at once, with no computers.
        s.set_user_role(&bro.id, Role::User).unwrap();
        let now_user = s.who(&t, 1).unwrap();
        assert_eq!(now_user, Who::User(bro.id.clone()));
        assert!(!now_user.is_admin());
        assert!(!s.can_access(&now_user, &pc, 1));
        s.set_user_role(&bro.id, Role::Admin).unwrap();
        assert!(s.who(&t, 1).unwrap().is_admin());
        assert!(s.set_user_role("ghost", Role::Admin).is_err());
        assert_eq!(Role::parse("admin"), Some(Role::Admin));
        assert_eq!(Role::parse("root"), None);
        assert_eq!(Role::User.as_str(), "user");
    }

    #[test]
    fn people_reach_their_computers_only_while_an_administrator_lets_them() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        let (pc, _, _) = s.register(Some(&tok), None, None, info("PC"), 0).unwrap();
        let anna = s
            .create_user("Anna", "anna", "12345678", Role::User, 0)
            .unwrap();
        let boss = s
            .create_user("Boss", "boss", "12345678", Role::Admin, 0)
            .unwrap();
        s.set_user_machines(&anna.id, &[pc.clone()]).unwrap();
        let who = Who::User(anna.id.clone());
        assert!(
            !s.can_access(&who, &pc, 100),
            "her computer, but nobody let her in yet"
        );
        assert!(s.can_access(&Who::Admin(Some(boss.id.clone())), &pc, 100));
        assert!(s.access_open(&boss.id, 100), "administrators always");

        // She asks; asking again keeps the first time.
        s.ask_access(&anna.id, 100).unwrap();
        s.ask_access(&anna.id, 150).unwrap();
        assert_eq!(s.users[&anna.id].access_asked, 100);
        assert!(s.ask_access(&boss.id, 100).is_err());
        assert!(s.ask_access("ghost", 100).is_err());

        // Only 1, 3, 6 or 12 hours, and only for people.
        for bad in [2, 13, 24] {
            assert!(s.set_user_access(&anna.id, bad, 200).is_err(), "{bad} h");
        }
        assert!(s.set_user_access(&boss.id, 12, 200).is_err());
        assert!(s.set_user_access("ghost", 12, 200).is_err());
        assert_eq!(s.users[&anna.id].access_asked, 100, "refusals change nothing");

        let until = s.set_user_access(&anna.id, 3, 200).unwrap();
        assert_eq!(until, 200 + 3 * 3600);
        assert_eq!(s.users[&anna.id].access_asked, 0, "the request is answered");
        assert!(s.can_access(&who, &pc, 200));
        assert!(s.can_access(&who, &pc, until - 1));
        assert!(!s.can_access(&who, &pc, until), "the window ends");

        // Taken away early (also how a request is turned down).
        s.set_user_access(&anna.id, 12, 300).unwrap();
        assert!(s.can_access(&who, &pc, 400));
        s.ask_access(&anna.id, 400).unwrap();
        assert_eq!(s.set_user_access(&anna.id, 0, 500).unwrap(), 0);
        assert!(!s.can_access(&who, &pc, 500));
        assert_eq!(s.users[&anna.id].access_asked, 0);

        // Saved state from before the window existed: nobody is let in.
        let mut v = serde_json::to_value(&s.users[&anna.id]).unwrap();
        v.as_object_mut().unwrap().remove("access_until");
        v.as_object_mut().unwrap().remove("access_asked");
        let old: User = serde_json::from_value(v).unwrap();
        assert_eq!((old.access_until, old.access_asked), (0, 0));
        assert!(!old.access_open(500));
    }

    #[test]
    fn computers_are_shared_between_users() {
        let mut s = Store::new("pw", 0);
        let tok = s.enroll_token.clone();
        let (a, _, _) = s.register(Some(&tok), None, None, info("B-pc"), 0).unwrap();
        let (b, _, _) = s.register(Some(&tok), None, None, info("a-pc"), 0).unwrap();
        let (c, _, _) = s.register(Some(&tok), None, None, info("c-pc"), 0).unwrap();
        let anna = s
            .create_user("Anna", "anna", "12345678", Role::User, 0)
            .unwrap();
        let olga = s
            .create_user("Olga", "olga", "12345678", Role::User, 0)
            .unwrap();
        s.set_user_machines(&anna.id, &[a.clone(), b.clone()])
            .unwrap();
        s.set_user_machines(&olga.id, &[a.clone()]).unwrap();
        assert_eq!(
            s.machines_of(&anna.id),
            [b.clone(), a.clone()],
            "sorted by name"
        );
        assert_eq!(s.machines[&a].users, [anna.id.clone(), olga.id.clone()]);
        let (ann, olg) = (Who::User(anna.id.clone()), Who::User(olga.id.clone()));
        s.set_user_access(&anna.id, 1, 0).unwrap();
        s.set_user_access(&olga.id, 1, 0).unwrap();
        assert!(s.can_access(&ann, &a, 1) && s.can_access(&olg, &a, 1));
        assert!(s.can_access(&ann, &b, 1) && !s.can_access(&olg, &b, 1));
        assert!(!s.can_access(&ann, &c, 1));

        // Taking one away leaves the others alone.
        s.set_user_machines(&anna.id, &[b.clone()]).unwrap();
        assert_eq!(s.machines[&a].users, [olga.id.clone()]);
        assert!(s.set_user_machines(&anna.id, &["ghost".into()]).is_err());
        assert_eq!(
            s.machines_of(&anna.id),
            [b.clone()],
            "a refused change changes nothing"
        );
        assert!(s.set_user_machines("ghost", &[]).is_err());

        // From the computer's side: each once, only real accounts.
        s.set_machine_users(&c, &[olga.id.clone(), anna.id.clone(), olga.id.clone()])
            .unwrap();
        assert_eq!(s.machines[&c].users, [olga.id.clone(), anna.id.clone()]);
        assert!(s.set_machine_users(&c, &["ghost".into()]).is_err());
        assert!(s.set_machine_users("ghost", &[]).is_err());
        s.set_machine_users(&c, &[]).unwrap();
        assert!(!s.can_access(&olg, &c, 1));

        s.delete_user(&olga.id).unwrap();
        assert!(s.machines[&a].users.is_empty());
    }

    #[test]
    fn old_state_files_keep_their_owners_and_accounts_are_users() {
        let old = serde_json::json!({
            "admin_hash": "x", "enroll_token": "t",
            "machines": {
                "m1": {"id": "m1", "name": "a", "hostname": "a", "os": "", "version": "", "target": "",
                       "secret_hash": "", "monitors": [], "first_seen": 0, "last_seen": 0, "owner": "u1"},
                "m2": {"id": "m2", "name": "b", "hostname": "b", "os": "", "version": "", "target": "",
                       "secret_hash": "", "monitors": [], "first_seen": 0, "last_seen": 0, "owner": null}
            },
            "users": {"u1": {"id": "u1", "name": "Anna", "login": "anna", "password_hash": "",
                             "enroll_token": "e", "created": 0}}
        });
        let s: Store = serde_json::from_value(old).unwrap();
        assert_eq!(s.machines["m1"].users, ["u1"]);
        assert!(s.machines["m2"].users.is_empty());
        assert_eq!(s.users["u1"].role, Role::User);
        let json = serde_json::to_value(&s).unwrap();
        assert!(json["machines"]["m1"].get("owner").is_none());
        assert_eq!(json["machines"]["m1"]["users"], serde_json::json!(["u1"]));
        let back: Store = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn own_password_change_keeps_this_sign_in_only() {
        let mut s = Store::new("pw", 0);
        let bro = s
            .create_user("Brother", "bro", "old-secret", Role::Admin, 0)
            .unwrap();
        let (here, _, _) = s.login_as("bro", "old-secret", 0).unwrap();
        let (elsewhere, _, _) = s.login_as("bro", "old-secret", 0).unwrap();
        s.set_user_password(&bro.id, "new-secret", Some(&here))
            .unwrap();
        assert!(
            s.who(&here, 1).is_some(),
            "the one changing it stays signed in"
        );
        assert!(s.who(&elsewhere, 1).is_none());
        s.set_user_password(&bro.id, "newer-secret", None).unwrap();
        assert!(s.who(&here, 1).is_none());
        assert!(s.set_user_password(&bro.id, "short", None).is_err());
        assert!(s.login_as("bro", "newer-secret", 0).is_some());
    }

    #[test]
    fn store_serializes() {
        let s = Store::new("pw", 0);
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("\"pw\""), "password never stored in clear");
        let back: Store = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }
}
