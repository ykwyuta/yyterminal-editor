use anyhow::Result;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use std::{
    io::{Read, Write},
    path::Path,
    sync::mpsc::{self, Receiver},
    thread,
};

pub struct Shell {
    pub screen: yy_term::Terminal,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    size: (u16, u16),
}
impl Shell {
    pub fn new(cwd: &Path) -> Result<Self> {
        let pair = portable_pty::native_pty_system().openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let program = std::env::var_os("SHELL").unwrap_or_else(|| {
            if cfg!(windows) {
                "cmd.exe".into()
            } else {
                "/bin/sh".into()
            }
        });
        let mut command = CommandBuilder::new(program);
        command.cwd(cwd);
        command.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let (tx, rx) = mpsc::sync_channel(32);
        thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            screen: yy_term::Terminal::new(80, 24, 2000),
            master: pair.master,
            child,
            writer,
            rx,
            size: (80, 24),
        })
    }
    /// Feeds pending output and returns how many lines entered the scrollback,
    /// so a view scrolled into history can stay on the same lines.
    pub fn poll(&mut self) -> Result<usize> {
        let pushed = self.screen.pushed_lines();
        for bytes in self.rx.try_iter().take(64) {
            self.screen.feed(&bytes);
        }
        let pushed = usize::try_from(self.screen.pushed_lines() - pushed).unwrap_or(usize::MAX);
        let replies = self.screen.take_responses();
        if !replies.is_empty() {
            self.send(&replies)?;
        }
        Ok(pushed)
    }
    /// Delivers a mouse wheel to the program the way xterm does.
    ///
    /// Returns `false` when the program neither tracks the mouse nor uses the
    /// alternate screen, so the caller should scroll its own scrollback.
    /// With mouse tracking one report per notch goes to the program; on the
    /// alternate screen without tracking each notch becomes `rows` cursor keys
    /// (xterm's alternate scroll mode), which full-screen pagers expect.
    pub fn wheel(
        &mut self,
        up: bool,
        notches: usize,
        rows: usize,
        at: (usize, usize),
        mods: yy_term::Mods,
    ) -> Result<bool> {
        let modes = self.screen.modes();
        let mut bytes = Vec::new();
        if modes.mouse != yy_term::MouseMode::Off {
            let button = if up {
                yy_term::Button::WheelUp
            } else {
                yy_term::Button::WheelDown
            };
            let col = at.0.min(self.screen.cols().saturating_sub(1));
            let row = at.1.min(self.screen.rows().saturating_sub(1));
            for _ in 0..notches.min(64) {
                if let Some(report) =
                    yy_term::keys::mouse(yy_term::MouseEvent::Press(button), col, row, mods, modes)
                {
                    bytes.extend_from_slice(&report);
                }
            }
        } else if modes.alt_screen {
            let key = if up {
                yy_term::Key::Up
            } else {
                yy_term::Key::Down
            };
            let arrow = yy_term::keys::encode(key, yy_term::Mods::default(), modes);
            for _ in 0..notches.saturating_mul(rows).min(192) {
                bytes.extend_from_slice(&arrow);
            }
        } else {
            return Ok(false);
        }
        if !bytes.is_empty() {
            self.send(&bytes)?;
        }
        Ok(true)
    }
    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let size = (cols.max(1), rows.max(1));
        if self.size != size {
            self.master.resize(PtySize {
                cols: size.0,
                rows: size.1,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            self.screen.resize(size.0 as usize, size.1 as usize);
            self.size = size;
        }
        Ok(())
    }
}
impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[cfg(test)]
mod tests {
    #[test]
    #[cfg(unix)]
    fn real_pty_round_trip_and_resize() -> anyhow::Result<()> {
        let mut shell = super::Shell::new(std::path::Path::new("/tmp"))?;
        shell.resize(100, 30)?;
        // Marker is assembled by the shell; the echoed input cannot satisfy the check.
        shell.send(b"printf '\\131\\131\\120\\124\\131\\117\\113\\n'\r")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            shell.poll()?;
            if shell.screen.screen_text().contains("YYPTYOK") {
                break;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "PTY output: {}",
                shell.screen.screen_text()
            );
            std::thread::yield_now();
        }
        assert_eq!(shell.screen.cols(), 100);
        Ok(())
    }
    #[cfg(unix)]
    fn wait_for(
        shell: &mut super::Shell,
        what: &str,
        mut done: impl FnMut(&super::Shell) -> bool,
    ) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            shell.poll()?;
            if done(shell) {
                return Ok(());
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; screen: {}",
                shell.screen.screen_text()
            );
            std::thread::yield_now();
        }
    }

    /// Runs a full-screen program that reads raw input, delivers one wheel notch
    /// and returns the hex dump of the bytes the program received.
    #[cfg(unix)]
    fn wheel_bytes(modes: &str, count: usize, rows: usize) -> anyhow::Result<String> {
        let mut shell = super::Shell::new(std::path::Path::new("/tmp"))?;
        shell.resize(80, 24)?;
        // stty runs before the modes are announced, so the wheel cannot reach a cooked tty.
        // The markers are assembled by printf; the echoed command cannot satisfy the check.
        shell.send(
            format!(
                "stty raw -echo; printf '{modes}'; printf '\\127\\110\\114<%s>\\105\\116\\104' \"$(head -c {count} | od -An -tx1 | tr -d ' \\n')\"\r"
            )
            .as_bytes(),
        )?;
        wait_for(&mut shell, "alternate screen", |s| {
            s.screen.modes().alt_screen
        })?;
        let sent = shell.wheel(true, 1, rows, (1, 2), yy_term::Mods::default())?;
        anyhow::ensure!(sent, "wheel was not delivered to the program");
        wait_for(&mut shell, "wheel bytes", |s| {
            s.screen.screen_text().contains(">END")
        })?;
        let text = shell.screen.screen_text();
        let start = text.find("WHL<").map(|i| i + 4);
        let end = text.find(">END");
        match (start, end) {
            (Some(a), Some(b)) => Ok(text[a..b].to_owned()),
            _ => anyhow::bail!("no wheel dump on screen: {text}"),
        }
    }

    #[test]
    #[cfg(unix)]
    fn wheel_goes_to_mouse_tracking_program() -> anyhow::Result<()> {
        // ESC [ < 6 4 ; 2 ; 3 M : SGR wheel-up at column 2, row 3.
        let got = wheel_bytes("\\033[?1049h\\033[?1000h\\033[?1006h", 10, 3)?;
        assert_eq!(got, "1b5b3c36343b323b334d");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn wheel_becomes_arrows_on_alternate_screen() -> anyhow::Result<()> {
        let got = wheel_bytes("\\033[?1049h", 9, 3)?;
        assert_eq!(got, "1b5b411b5b411b5b41");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn wheel_stays_local_on_main_screen_and_poll_counts_history() -> anyhow::Result<()> {
        let mut shell = super::Shell::new(std::path::Path::new("/tmp"))?;
        shell.resize(80, 10)?;
        let sent = shell.wheel(true, 1, 3, (0, 0), yy_term::Mods::default())?;
        assert!(!sent);
        shell.send(b"i=0; while [ $i -lt 40 ]; do echo line$i; i=$((i+1)); done; printf '\\104\\117\\116\\105\\n'\r")?;
        let mut pushed = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !shell.screen.screen_text().contains("DONE") {
            pushed += shell.poll()?;
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "PTY output: {}",
                shell.screen.screen_text()
            );
            std::thread::yield_now();
        }
        assert!(pushed >= 30, "pushed {pushed}");
        assert_eq!(pushed, shell.screen.history_len());
        Ok(())
    }
}
