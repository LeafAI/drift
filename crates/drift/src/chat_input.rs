//! The terminal-chat side of `/input`.
//!
//! Chat mode reads the keyboard with `rustyline`, which blocks and cannot be woken from outside.
//! So the first time an input source starts, the keyboard is handed over to a plain line reader
//! running on its own thread, and the chat loop waits on the keyboard and the sources together
//! ([`wait_next`]). Until then nothing here is used and chat behaves exactly as before.
//!
//! Permission and `ask_user` prompts need the keyboard too, so once it has been handed over they
//! read their answer through the same channel ([`read_answer`]) instead of from stdin directly.

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tokio::sync::{Mutex, mpsc};

use crate::acp_server::CancelToken;
use crate::input_source::InputHost;

/// The keyboard once it has been handed over: lines typed by the user.
pub(crate) type SharedKeyboard = Arc<Mutex<mpsc::Receiver<String>>>;

/// Starts reading stdin line by line on its own thread. The channel closes at end of input.
pub(crate) fn spawn_plain_keyboard() -> SharedKeyboard {
    let (tx, rx) = mpsc::channel::<String>(64);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        loop {
            let mut line = String::new();
            match input.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Arc::new(Mutex::new(rx))
}

/// What the chat loop was woken by.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// The user typed a line.
    Line(String),
    /// An input source completed a message.
    Source(String),
    /// Standard input ended.
    KeyboardClosed,
    /// An input source ended by itself.
    SourceEnded,
}

/// Waits for whichever happens first: the user's next line (if the keyboard is still open), a
/// message from an input source, or an input source ending. A source's message wins a tie.
pub(crate) async fn wait_next(
    keyboard: Option<&SharedKeyboard>,
    messages: &mut mpsc::UnboundedReceiver<String>,
    ended: &mut mpsc::UnboundedReceiver<()>,
) -> Next {
    tokio::select! {
        biased;
        Some(text) = messages.recv() => Next::Source(text),
        Some(()) = ended.recv() => Next::SourceEnded,
        line = async {
            match keyboard {
                Some(kb) => kb.lock().await.recv().await,
                None => std::future::pending().await,
            }
        } => match line {
            Some(line) => Next::Line(line),
            None => Next::KeyboardClosed,
        },
    }
}

/// Reads the user's answer to a permission or `ask_user` prompt. Through the handed-over keyboard
/// when there is one (a turn cancelled meanwhile gets an empty answer rather than waiting for a
/// line nobody will type), else straight from stdin as chat always has.
pub(crate) async fn read_answer(keyboard: &Option<SharedKeyboard>, cancel: &CancelToken) -> String {
    let Some(keyboard) = keyboard else {
        return tokio::task::spawn_blocking(crate::chat_prompt::read_line_blocking)
            .await
            .unwrap_or_default();
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => String::new(),
        line = async { keyboard.lock().await.recv().await } => {
            line.map(|l| l.trim().to_string()).unwrap_or_default()
        }
    }
}

/// Decides how echoed text is laid out on the terminal: each echoed line starts with a marker so
/// it can be told from the agent's own output, and an idle `> ` prompt is cleared first.
#[derive(Default)]
pub(crate) struct EchoLayout {
    mid_line: bool,
}

const ECHO_MARKER: &str = "📥 ";

impl EchoLayout {
    /// The text to print for `text`. `prompt_visible` says a `> ` prompt is on screen without a
    /// line break after it, and `tty` whether it can be erased in place.
    pub(crate) fn render(&mut self, text: &str, prompt_visible: bool, tty: bool) -> String {
        let mut out = String::new();
        let mut first = true;
        for piece in text.split_inclusive('\n') {
            if !self.mid_line {
                if first && prompt_visible {
                    out.push_str(if tty { "\r\x1b[2K" } else { "\n" });
                }
                out.push_str(ECHO_MARKER);
            }
            out.push_str(piece);
            self.mid_line = !piece.ends_with('\n');
            first = false;
        }
        out
    }
}

/// What the chat loop shares with the input sources it started.
pub(crate) struct ChatScreen {
    /// A `> ` prompt is waiting for the user, with nothing printed after it.
    pub prompt_visible: AtomicBool,
    layout: std::sync::Mutex<EchoLayout>,
    tty: bool,
}

impl ChatScreen {
    pub(crate) fn new() -> Self {
        use std::io::IsTerminal;
        Self {
            prompt_visible: AtomicBool::new(false),
            layout: std::sync::Mutex::new(EchoLayout::default()),
            tty: std::io::stdout().is_terminal(),
        }
    }

    pub(crate) fn show_prompt(&self) {
        print!("> ");
        let _ = std::io::stdout().flush();
        self.prompt_visible.store(true, Ordering::SeqCst);
    }

    fn echo(&self, text: &str) {
        let visible = self.prompt_visible.swap(false, Ordering::SeqCst);
        let rendered = match self.layout.lock() {
            Ok(mut layout) => layout.render(text, visible, self.tty),
            Err(poisoned) => poisoned.into_inner().render(text, visible, self.tty),
        };
        print!("{rendered}");
        let _ = std::io::stdout().flush();
    }
}

/// An input source's way into the terminal chat loop.
pub(crate) struct ChatInputHost {
    messages: mpsc::UnboundedSender<String>,
    ended: mpsc::UnboundedSender<()>,
    screen: Arc<ChatScreen>,
}

impl ChatInputHost {
    pub(crate) fn new(
        messages: mpsc::UnboundedSender<String>,
        ended: mpsc::UnboundedSender<()>,
        screen: Arc<ChatScreen>,
    ) -> Self {
        Self { messages, ended, screen }
    }
}

#[async_trait]
impl InputHost for ChatInputHost {
    async fn echo(&self, text: String) {
        self.screen.echo(&text);
    }

    async fn deliver(&self, text: String) {
        if self.messages.send(text).is_err() {
            tracing::warn!("input source: the chat loop is gone, a line was dropped");
        }
    }

    async fn notify(&self, text: String) {
        self.screen.prompt_visible.store(false, Ordering::SeqCst);
        println!("{text}");
        let _ = self.ended.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn keyboard() -> (mpsc::Sender<String>, SharedKeyboard) {
        let (tx, rx) = mpsc::channel(8);
        (tx, Arc::new(Mutex::new(rx)))
    }

    fn channels() -> (
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<String>,
        mpsc::UnboundedSender<()>,
        mpsc::UnboundedReceiver<()>,
    ) {
        let (m_tx, m_rx) = mpsc::unbounded_channel();
        let (e_tx, e_rx) = mpsc::unbounded_channel();
        (m_tx, m_rx, e_tx, e_rx)
    }

    #[tokio::test]
    async fn wait_next_returns_what_the_user_typed() {
        let (kb_tx, kb) = keyboard();
        let (_m_tx, mut m_rx, _e_tx, mut e_rx) = channels();
        kb_tx.send("hello\n".into()).await.unwrap();
        assert_eq!(wait_next(Some(&kb), &mut m_rx, &mut e_rx).await, Next::Line("hello\n".into()));
    }

    #[tokio::test]
    async fn wait_next_returns_a_source_message_while_the_user_is_idle() {
        let (_kb_tx, kb) = keyboard();
        let (m_tx, mut m_rx, _e_tx, mut e_rx) = channels();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            m_tx.send("from the source".into()).unwrap();
            m_tx
        });
        assert_eq!(
            wait_next(Some(&kb), &mut m_rx, &mut e_rx).await,
            Next::Source("from the source".into())
        );
        drop(wake.await.unwrap());
    }

    #[tokio::test]
    async fn wait_next_prefers_a_source_message_over_a_typed_line_and_loses_neither() {
        let (kb_tx, kb) = keyboard();
        let (m_tx, mut m_rx, _e_tx, mut e_rx) = channels();
        kb_tx.send("typed\n".into()).await.unwrap();
        m_tx.send("sourced".into()).unwrap();
        assert_eq!(
            wait_next(Some(&kb), &mut m_rx, &mut e_rx).await,
            Next::Source("sourced".into())
        );
        assert_eq!(wait_next(Some(&kb), &mut m_rx, &mut e_rx).await, Next::Line("typed\n".into()));
    }

    #[tokio::test]
    async fn wait_next_hands_over_a_sources_last_message_before_noticing_it_ended() {
        let (_kb_tx, kb) = keyboard();
        let (m_tx, mut m_rx, e_tx, mut e_rx) = channels();
        // A source prints its last line and exits: both are ready at once. The line must not be
        // lost to the end notice.
        m_tx.send("last words".into()).unwrap();
        e_tx.send(()).unwrap();
        assert_eq!(
            wait_next(Some(&kb), &mut m_rx, &mut e_rx).await,
            Next::Source("last words".into())
        );
        assert_eq!(wait_next(Some(&kb), &mut m_rx, &mut e_rx).await, Next::SourceEnded);
    }

    #[tokio::test]
    async fn wait_next_reports_a_closed_keyboard_and_an_ended_source() {
        let (kb_tx, kb) = keyboard();
        let (_m_tx, mut m_rx, e_tx, mut e_rx) = channels();
        drop(kb_tx);
        assert_eq!(wait_next(Some(&kb), &mut m_rx, &mut e_rx).await, Next::KeyboardClosed);
        e_tx.send(()).unwrap();
        assert_eq!(wait_next(Some(&kb), &mut m_rx, &mut e_rx).await, Next::SourceEnded);
    }

    #[tokio::test]
    async fn wait_next_without_a_keyboard_waits_for_the_sources_only() {
        let (m_tx, mut m_rx, _e_tx, mut e_rx) = channels();
        let pending =
            tokio::time::timeout(Duration::from_millis(80), wait_next(None, &mut m_rx, &mut e_rx))
                .await;
        assert!(pending.is_err(), "nothing to wait on but the sources, and they are quiet");
        m_tx.send("x".into()).unwrap();
        assert_eq!(wait_next(None, &mut m_rx, &mut e_rx).await, Next::Source("x".into()));
    }

    #[tokio::test]
    async fn read_answer_takes_the_next_typed_line_trimmed() {
        let (kb_tx, kb) = keyboard();
        kb_tx.send("  y  \n".into()).await.unwrap();
        assert_eq!(read_answer(&Some(kb), &CancelToken::default()).await, "y");
    }

    #[tokio::test]
    async fn read_answer_gives_up_with_an_empty_answer_when_the_turn_is_cancelled() {
        let (_kb_tx, kb) = keyboard();
        let cancel = CancelToken::default();
        let waiting = tokio::spawn({
            let cancel = cancel.clone();
            async move { read_answer(&Some(kb), &cancel).await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
        let answer = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("must not keep waiting for a line")
            .unwrap();
        assert_eq!(answer, "");
    }

    #[tokio::test]
    async fn read_answer_on_a_closed_keyboard_is_empty() {
        let (kb_tx, kb) = keyboard();
        drop(kb_tx);
        assert_eq!(read_answer(&Some(kb), &CancelToken::default()).await, "");
    }

    #[test]
    fn echo_layout_marks_each_new_line_once_even_when_text_arrives_in_pieces() {
        let mut layout = EchoLayout::default();
        let mut out = String::new();
        for piece in ["hel", "lo ", "world\n", "next\n"] {
            out.push_str(&layout.render(piece, false, false));
        }
        assert_eq!(out, "📥 hello world\n📥 next\n");
    }

    #[test]
    fn echo_layout_handles_several_lines_in_one_piece() {
        let mut layout = EchoLayout::default();
        assert_eq!(layout.render("a\nb\npartial", false, false), "📥 a\n📥 b\n📥 partial");
        assert_eq!(layout.render(" more\n", false, false), " more\n");
    }

    #[test]
    fn echo_layout_clears_the_idle_prompt_only_before_the_first_line() {
        let mut layout = EchoLayout::default();
        assert_eq!(layout.render("a\nb\n", true, true), "\r\x1b[2K📥 a\n📥 b\n");
        let mut layout = EchoLayout::default();
        assert_eq!(layout.render("a\n", true, false), "\n📥 a\n");
        let mut layout = EchoLayout::default();
        layout.render("half", false, true);
        assert_eq!(
            layout.render(" way\n", true, true),
            " way\n",
            "mid-line: the prompt is not there"
        );
    }

    #[test]
    fn echo_layout_of_nothing_is_nothing() {
        assert_eq!(EchoLayout::default().render("", true, true), "");
    }
}
