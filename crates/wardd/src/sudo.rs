//! `ward ssh --sudo`: the remote command runs under `sudo`, and the daemon answers the
//! `sudo` prompt itself (S1, S3).
//!
//! - **Which password**: the secret extra field of the server entry whose variable name
//!   is `SUDO_PASSWORD` (`sudo_password`, `sudo-password`…), when there is one; without
//!   it, the entry's SSH password. An extra with that name that is not secret is refused
//!   (nothing runs): a plain text field is not guarded like a secret. A key entry without
//!   the extra has no password to give and is refused too.
//! - **Remote command**: `sudo -S -k -p <marker> -- /bin/sh -c '<command>'`. The words
//!   of the command are joined by one space (as `ssh` joins them) and go inside single
//!   quotes, so the whole command (`cd x && y`) runs under `sudo`. `-k` ignores a cached
//!   `sudo` timestamp: the prompt always comes when the rule asks for a password. The
//!   marker is random per session (`WARDSUDO` + 32 letters and digits), with nothing the
//!   remote shell or the `%` escapes of `sudo` would change.
//! - **Who types the password**: the daemon, on the child's input (the `ssh` channel),
//!   only after the marker shows up on the child's `stderr`, and only once. Never in argv,
//!   environment, file or log. The marker is taken out of the output.
//! - **No prompt**: (`NOPASSWD`) the first byte on `stdout`, the end of `stderr` or
//!   [`PROMPT_DEADLINE`] gives up on the password: nothing is written and the input of
//!   the CLI goes straight to the command.
//! - **Wrong password**: a second marker after the password means `sudo` refused it;
//!   the session's group dies right away (the CLI's input would become a new password
//!   attempt) and the CLI gets [`MSG_REFUSED`].
//! - **The CLI's input**: held until `sudo` took the password, then goes to the command
//!   as in `ward ssh` (a script that waits for an "s" still works). Taken = the first
//!   byte on `stdout` after the password, or [`SETTLE`] without a second prompt; before
//!   that, the input would become a new password attempt of `sudo -S`. Without a prompt,
//!   it goes right away. With the input declared null (D68), the child's input closes
//!   right after the password.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ward_core::entry::{Auth, Data, Entry, ExtraValue, Secret, variable_name};
use zeroize::Zeroizing;

/// Name (as a variable, D10) of the extra field with the `sudo` password.
pub const EXTRA_NAME: &str = "SUDO_PASSWORD";
/// Prefix of the prompt marker.
const MARKER_PREFIX: &[u8] = b"WARDSUDO";
/// How long the daemon waits for the `sudo` prompt (connection included) before giving
/// up on the password and letting the CLI's input through.
pub const PROMPT_DEADLINE: Duration = Duration::from_secs(90);
/// After the password, how long without a second prompt (and without output) counts as
/// "`sudo` took it" (a wrong password comes back with the prompt after the failure delay
/// of PAM, usually 2 s).
pub const SETTLE: Duration = Duration::from_secs(4);
/// Notice to the CLI when `sudo` asks for the password a second time.
pub const MSG_REFUSED: &[u8] =
    "ward: o sudo recusou a senha da entrada; a sessão foi encerrada\n".as_bytes();

/// Why `--sudo` does not apply to the entry (nothing runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a server entry.
    NotServer,
    /// The `SUDO_PASSWORD` extra exists but is not secret.
    PlainExtra,
    /// Key entry without the `SUDO_PASSWORD` extra.
    NoPassword,
    /// The password has a line break (`sudo -S` reads one line).
    LineBreak,
}

impl Refusal {
    /// Fixed text for the daemon's log (no value).
    pub fn text(self) -> &'static str {
        match self {
            Refusal::NotServer => "sudo: a entrada não é servidor",
            Refusal::PlainExtra => "sudo: o extra SUDO_PASSWORD não está marcado como secreto",
            Refusal::NoPassword => "sudo: entrada com chave e sem o extra SUDO_PASSWORD",
            Refusal::LineBreak => "sudo: a senha tem quebra de linha",
        }
    }
}

/// The `sudo` password of the entry: the secret extra `SUDO_PASSWORD`, or the SSH
/// password as the default.
pub fn password_of(e: &Entry) -> Result<Secret, Refusal> {
    let Data::Server(s) = e.data() else {
        return Err(Refusal::NotServer);
    };
    let extra = e
        .extras()
        .iter()
        .find(|x| variable_name(x.name()) == EXTRA_NAME);
    let value = match (extra.map(|x| x.value()), &s.auth) {
        (Some(ExtraValue::Secret(v)), _) => v,
        (Some(ExtraValue::Text(_)), _) => return Err(Refusal::PlainExtra),
        (None, Auth::Password(v)) => v,
        (None, Auth::Key { .. }) => return Err(Refusal::NoPassword),
    };
    if value.expose().iter().any(|&b| b == b'\n' || b == b'\r') {
        return Err(Refusal::LineBreak);
    }
    Ok(Secret::from_bytes(value.expose().to_vec()))
}

/// New random marker (`WARDSUDO` + 32 letters and digits).
pub fn new_marker() -> Option<Vec<u8>> {
    let t = ward_core::generator::connect_token().ok()?;
    let mut m = MARKER_PREFIX.to_vec();
    m.extend_from_slice(t.expose());
    Some(m)
}

/// The remote command (one word: `ssh` joins the words with spaces and the remote shell
/// reads them). `None` when the marker is out of format.
pub fn remote_command(marker: &[u8], command: &[Zeroizing<Vec<u8>>]) -> Option<Zeroizing<Vec<u8>>> {
    if !marker.starts_with(MARKER_PREFIX) || !marker.iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    let mut c = Zeroizing::new(Vec::new());
    c.extend_from_slice(b"sudo -S -k -p ");
    c.extend_from_slice(marker);
    c.extend_from_slice(b" -- /bin/sh -c '");
    for (i, word) in command.iter().enumerate() {
        if i > 0 {
            c.push(b' ');
        }
        for &b in word.iter() {
            if b == b'\'' {
                c.extend_from_slice(b"'\\''");
            } else {
                c.push(b);
            }
        }
    }
    c.push(b'\'');
    Some(c)
}

/// What the input writer does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Still waiting for the prompt.
    Waiting,
    /// The prompt came: write the password.
    Password,
    /// No prompt (output first, end of `stderr` or deadline): never write it.
    GiveUp,
}

#[derive(Debug)]
struct GateState {
    step: Step,
    /// How many markers were seen.
    prompts: u32,
    /// Some byte came on `stdout` (or the output ended).
    output: bool,
}

/// Shared between the output readers and the input writer.
#[derive(Debug, Clone)]
pub struct Gate(Arc<(Mutex<GateState>, Condvar)>);

impl Default for Gate {
    fn default() -> Self {
        Gate(Arc::new((
            Mutex::new(GateState {
                step: Step::Waiting,
                prompts: 0,
                output: false,
            }),
            Condvar::new(),
        )))
    }
}

impl Gate {
    fn with<T>(&self, f: impl FnOnce(&mut GateState) -> T) -> T {
        let (m, c) = &*self.0;
        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
        let r = f(&mut st);
        c.notify_all();
        r
    }

    /// A marker on `stderr`. `true`: `sudo` asked again after the password (refused);
    /// the session must die.
    pub fn prompt(&self) -> bool {
        self.with(|st| {
            st.prompts += 1;
            match st.step {
                Step::Waiting => {
                    st.step = Step::Password;
                    false
                }
                // After the password: `sudo` refused it. After giving up: the command
                // printed a marker; still nothing is written, but the session ends the
                // same way (no input becomes a password attempt).
                Step::Password | Step::GiveUp => true,
            }
        })
    }

    /// Output on `stdout`, end of `stderr` or end of the session: no prompt anymore.
    pub fn give_up(&self) {
        self.with(|st| {
            st.output = true;
            if st.step == Step::Waiting {
                st.step = Step::GiveUp;
            }
        });
    }

    /// After the password: waits until `sudo` took it (output, or `settle` without a
    /// second prompt). `false`: it asked again (the session is dying; nothing more goes
    /// to the child's input).
    pub fn wait_taken(&self, settle: Duration) -> bool {
        let (m, c) = &*self.0;
        let limit = Instant::now() + settle;
        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.prompts > 1 {
                return false;
            }
            if st.output {
                return true;
            }
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            st = c
                .wait_timeout(st, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Waits for the decision, up to `deadline` (then gives up).
    pub fn wait(&self, deadline: Duration) -> Step {
        let (m, c) = &*self.0;
        let limit = Instant::now() + deadline;
        let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
        while st.step == Step::Waiting {
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() {
                st.step = Step::GiveUp;
                break;
            }
            st = c
                .wait_timeout(st, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        st.step
    }
}

/// Takes the marker out of the `stderr` stream, piece by piece. Only bytes that may be
/// the start of the marker at the end of a piece are held (the marker is random and
/// says nothing about the secret, D34 revised).
#[derive(Debug)]
pub struct Filter {
    marker: Vec<u8>,
    held: Zeroizing<Vec<u8>>,
}

impl Filter {
    pub fn new(marker: Vec<u8>) -> Filter {
        Filter {
            marker,
            held: Zeroizing::new(Vec::new()),
        }
    }

    /// Passes `input` to `out` without the markers; returns how many markers it found.
    pub fn feed(&mut self, input: &[u8], out: &mut Zeroizing<Vec<u8>>) -> u32 {
        let mut buf = Zeroizing::new(Vec::with_capacity(self.held.len() + input.len()));
        buf.extend_from_slice(&self.held);
        buf.extend_from_slice(input);
        zeroize::Zeroize::zeroize(&mut *self.held);
        self.held.clear();
        let m = &self.marker;
        let mut found = 0;
        let mut i = 0;
        while i < buf.len() {
            if buf[i..].starts_with(m) {
                found += 1;
                i += m.len();
                continue;
            }
            // A tail that may still become the marker stays for the next piece.
            if buf.len() - i < m.len() && m.starts_with(&buf[i..]) {
                self.held.extend_from_slice(&buf[i..]);
                break;
            }
            out.push(buf[i]);
            i += 1;
        }
        found
    }

    /// End of the stream: what was held goes out.
    pub fn finish(&mut self, out: &mut Zeroizing<Vec<u8>>) {
        out.extend_from_slice(&self.held);
        zeroize::Zeroize::zeroize(&mut *self.held);
        self.held.clear();
    }
}

/// What the session of `ward ssh --sudo` needs (moved into
/// [`crate::execution::Preparation`]).
pub(crate) struct SudoFeed {
    pub(crate) password: Secret,
    pub(crate) marker: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(v: &[&str]) -> Vec<Zeroizing<Vec<u8>>> {
        v.iter()
            .map(|w| Zeroizing::new(w.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn remote_command_quotes_the_whole_command() {
        let m = b"WARDSUDOabc123".to_vec();
        let c = remote_command(&m, &words(&["cd /srv && echo", "it's"])).unwrap();
        assert_eq!(
            &c[..],
            b"sudo -S -k -p WARDSUDOabc123 -- /bin/sh -c 'cd /srv && echo it'\\''s'"
        );
    }

    #[test]
    fn attack_marker_out_of_format_is_refused() {
        for bad in [&b"WARDSUDO a"[..], b"WARDSUDO%u", b"outro", b"WARDSUDO'x"] {
            assert!(remote_command(bad, &words(&["id"])).is_none());
        }
    }

    #[test]
    fn filter_strips_marker_even_split_across_pieces() {
        let m = b"WARDSUDOxyz".to_vec();
        let mut f = Filter::new(m);
        let mut out = Zeroizing::new(Vec::new());
        assert_eq!(f.feed(b"aviso\nWARD", &mut out), 0);
        assert_eq!(&out[..], b"aviso\n");
        assert_eq!(f.feed(b"SUDOxyzSorry\nWARDSUDOxyz", &mut out), 2);
        assert_eq!(f.feed(b"WARDS", &mut out), 0);
        f.finish(&mut out);
        assert_eq!(&out[..], b"aviso\nSorry\nWARDS");
    }

    #[test]
    fn gate_password_once_and_second_prompt_kills() {
        let g = Gate::default();
        assert!(!g.prompt());
        assert_eq!(g.wait(Duration::from_millis(10)), Step::Password);
        assert!(g.prompt(), "second prompt: refused");
        assert!(!g.wait_taken(Duration::from_secs(5)));
        let g = Gate::default();
        assert!(!g.prompt());
        assert!(g.wait_taken(Duration::from_millis(20)), "settled");
        g.give_up();
        assert!(
            g.wait_taken(Duration::from_secs(5)),
            "output after the password"
        );
    }

    #[test]
    fn gate_gives_up_on_output_or_deadline() {
        let g = Gate::default();
        g.give_up();
        assert_eq!(g.wait(Duration::from_secs(5)), Step::GiveUp);
        assert!(g.prompt(), "marker after giving up never writes");
        let g = Gate::default();
        assert_eq!(g.wait(Duration::from_millis(20)), Step::GiveUp);
    }
}
