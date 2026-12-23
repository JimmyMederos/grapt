//! Preserve the VT parser, reading safe Win32 records for resize and focus.
//! One console reader; no polling timer while idle and no competing stdin read.
use crate::input_bytes::Parser;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm_winapi::{Console, ConsoleMode, Handle, HandleType, InputRecord};
use std::sync::mpsc::{self, Receiver, SyncSender};

/// Keep console mode changes on the UI thread so shutdown cannot race a
/// reader that enables VT input after the terminal has already been restored.
pub struct Mode {
    console: ConsoleMode,
    original: u32,
}

impl Mode {
    pub fn enter() -> Result<Self, std::io::Error> {
        let handle = Handle::new(HandleType::InputHandle)?;
        let console = ConsoleMode::from(handle);
        let original = console.mode()?;
        console.set_mode((original | 0x0200 | 0x0008 | 0x0010 | 0x0080) & !0x0040)?;
        Ok(Self { console, original })
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        // The input handle can outlive stdout. Restore its exact flags even
        // when the output guard had to skip every terminal write.
        let _ = self.console.set_mode(self.original);
    }
}

type NativeRecord = std::io::Result<InputRecord>;

/// Maximum already-queued records past `batch::LIMIT` drained to finish an
/// open VT control sequence or UTF-16 surrogate pair without slicing it.
const VT_TAIL_LIMIT: usize = 32;

// Advisory framing hint for `read_records`: any drift after an expired Esc or
// held Ctrl+C only allows at most `VT_TAIL_LIMIT` already-queued records.
fn observe_vt_tail(
    key: &crossterm_winapi::KeyEventRecord,
    tail: &mut crate::input_bytes::ControlTail,
    high: &mut Option<u16>,
) {
    let modifiers = console_modifiers(key.control_key_state);
    if special_key(key.virtual_key_code, modifiers).is_some() || key.u_char == 0 {
        return;
    }
    let unit = key.u_char;
    for _ in 0..key.repeat_count.clamp(1, 4) {
        if (0xd800..=0xdbff).contains(&unit) {
            *high = Some(unit);
            continue;
        }
        let ch = if let Some(first) = high.take() {
            char::decode_utf16([first, unit])
                .next()
                .and_then(Result::ok)
        } else {
            char::from_u32(u32::from(unit))
        };
        let Some(ch) = ch else {
            continue;
        };
        let mut buffer = [0; 4];
        tail.feed(ch.encode_utf8(&mut buffer).as_bytes());
    }
}

// Drain only records already available; a single key never waits for another.
// Keep a bounded read atomic through decoding so one burst needs one echo paint.
fn read_records(
    records: &SyncSender<Vec<NativeRecord>>,
    wake: &SyncSender<()>,
    activity: &super::State,
) -> std::io::Result<()> {
    let handle = Handle::new(HandleType::InputHandle)?;
    let console = Console::from(handle);
    let limit = super::batch::LIMIT;
    let max_records = limit + VT_TAIL_LIMIT;
    let mut tail = crate::input_bytes::ControlTail::default();
    let mut high = None;
    loop {
        let mut batch = Vec::with_capacity(limit);
        let mut stopped = false;
        while batch.len() < limit || (batch.len() < max_records && (tail.open() || high.is_some()))
        {
            let record = console.read_single_input_event();
            stopped = record.is_err();
            if matches!(&record, Ok(InputRecord::KeyEvent(key)) if key.key_down)
                || matches!(&record, Ok(InputRecord::MouseEvent(mouse)) if mouse.event_flags == crossterm_winapi::EventFlags::MouseWheeled || mouse.button_state.left_button())
            {
                activity.activity(wake);
            } else if activity.observing() {
                let _ = wake.try_send(());
            }
            if let Ok(InputRecord::KeyEvent(key)) = &record {
                if key.key_down {
                    observe_vt_tail(key, &mut tail, &mut high);
                }
            }
            batch.push(record);
            if stopped {
                break;
            }
            match console.number_of_console_input_events() {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    if records.send(batch).is_err() {
                        return Ok(());
                    }
                    return Err(error);
                }
            }
        }
        if records.send(batch).is_err() {
            return Ok(());
        }
        if stopped {
            return Ok(());
        }
    }
}

pub fn start(
    wake: SyncSender<()>,
    activity: std::sync::Arc<super::State>,
) -> Result<Receiver<super::batch::Packet>, std::io::Error> {
    let (output, receiver) = mpsc::sync_channel(1);
    let (records, input) = mpsc::sync_channel(1);
    let reader_wake = wake.clone();
    let reader_activity = activity.clone();
    let _reader = std::thread::Builder::new()
        .name("tui-r-console-records".into())
        .spawn(move || {
            let result = read_records(&records, &reader_wake, &reader_activity);
            if let Err(error) = result {
                let error = Err(error);
                let _ = records.send(vec![error]);
            }
        })?;
    let _decoder = std::thread::Builder::new()
        .name("tui-r-console-decode".into())
        .spawn(move || {
            let closed = wake.clone();
            decode_console(input, output, wake, activity);
            // The output sender is gone by now, so this wake shows the loop a
            // closed input rather than an empty one.
            let _ = closed.try_send(());
        })?;
    Ok(receiver)
}

fn decode_console(
    input: Receiver<Vec<NativeRecord>>,
    output: SyncSender<super::batch::Packet>,
    wake: SyncSender<()>,
    activity: std::sync::Arc<super::State>,
) {
    let mut decoder = Decoder {
        parser: Parser::new(),
        started: tokio::time::Instant::now(),
        high: None,
        interrupt: Interrupt::default(),
    };
    loop {
        let generation = activity.generation();
        let polled = if activity.observing() {
            crate::record_input::poll_for(
                &mut decoder.parser,
                &input,
                || decoder.started.elapsed(),
                std::time::Duration::from_millis(5),
            )
        } else {
            crate::record_input::poll(&mut decoder.parser, &input, || decoder.started.elapsed())
        };
        let (record, events) = match polled {
            Ok(value) => value,
            Err(error) => {
                let _ = output.send(vec![Err(error.into())]);
                let _ = wake.try_send(());
                return;
            }
        };
        let mut expired = super::batch::Batch::new(&output, &wake);
        for event in events {
            if !expired.push(event.map_err(super::InputError::from)) {
                return;
            }
        }
        if !expired.flush() {
            return;
        }
        let Some(records) = record else {
            if activity.observing() && activity.requested() {
                let empty = match Handle::new(HandleType::InputHandle)
                    .and_then(|handle| Console::from(handle).number_of_console_input_events())
                {
                    Ok(count) => count == 0,
                    Err(error) => {
                        let _ = output.send(vec![Err(error.into())]);
                        let _ = wake.try_send(());
                        return;
                    }
                };
                activity.acknowledge(
                    decoder.parser.idle() && decoder.high.is_none() && empty,
                    generation,
                    &wake,
                );
            }
            continue;
        };
        if !decoder.decode_records(records, &output, &wake) {
            return;
        }
    }
}

struct Decoder {
    parser: Parser,
    started: tokio::time::Instant,
    high: Option<u16>,
    interrupt: Interrupt,
}

/// One physical Ctrl+C is one press, however Windows reports holding it: a
/// repeat count, or further key-down records before the key-up. Ctrl+C asks
/// to interrupt and, pressed again, to quit, so one hold must never do both.
/// A record translated from VT input names no key and never gets a key-up:
/// each one is a single press of its own.
#[derive(Default)]
struct Interrupt {
    held: bool,
}

impl Interrupt {
    /// How many presses one key-down record carries.
    fn presses(&mut self, u_char: u16, virtual_key_code: u16, repeat_count: u16) -> u16 {
        match (u_char, virtual_key_code) {
            (0x03, 0) => 1,
            (0x03, _) => u16::from(!std::mem::replace(&mut self.held, true)),
            _ => repeat_count.max(1),
        }
    }

    /// Releasing C or Ctrl ends the hold.
    fn release(&mut self, virtual_key_code: u16) {
        if matches!(virtual_key_code, 0x43 | 0x11) {
            self.held = false;
        }
    }
}

impl Decoder {
    fn decode_records(
        &mut self,
        records: Vec<NativeRecord>,
        output: &SyncSender<super::batch::Packet>,
        wake: &SyncSender<()>,
    ) -> bool {
        let mut batch = super::batch::Batch::new(output, wake);
        for record in records {
            let mut events = Vec::new();
            match record {
                Err(error) => {
                    let _ = batch.push(Err(super::InputError::Io(error)));
                    let _ = batch.flush();
                    return false;
                }
                Ok(InputRecord::MouseEvent(mouse)) => {
                    let modifiers = console_modifiers(mouse.control_key_state);
                    if let Some(event) = crate::mouse::native(
                        mouse.event_flags,
                        mouse.button_state,
                        mouse.mouse_position,
                        modifiers,
                    ) {
                        if !matches!(
                            event,
                            Event::Mouse(crossterm::event::MouseEvent {
                                kind: crossterm::event::MouseEventKind::Moved,
                                ..
                            })
                        ) {
                            events.push(event);
                        }
                    }
                }
                Ok(InputRecord::FocusEvent(record)) => {
                    // A key-up can be delivered to another window.
                    self.interrupt = Interrupt::default();
                    events.push(crate::record_input::focus(record.set_focus));
                }
                Ok(InputRecord::WindowBufferSizeEvent(_)) => {
                    if let Ok((width, height)) = crossterm::terminal::size() {
                        events.push(Event::Resize(width, height));
                    }
                }
                Ok(InputRecord::KeyEvent(key)) if key.key_down => {
                    if !self.decode_key(key, &mut events, &mut batch) {
                        return false;
                    }
                }
                Ok(InputRecord::KeyEvent(key)) => self.interrupt.release(key.virtual_key_code),
                _ => {}
            }
            for event in events {
                if !self.push_event(&mut batch, Ok(event)) {
                    return false;
                }
            }
        }
        if !batch.flush() {
            return false;
        }
        self.note_flush_block(&mut batch);
        true
    }

    fn note_flush_block(&mut self, batch: &mut super::batch::Batch<'_>) {
        let blocked = batch.take_blocked();
        if !blocked.is_zero() {
            self.parser.shift_escape(blocked, self.started.elapsed());
        }
    }

    fn push_event(
        &mut self,
        batch: &mut super::batch::Batch<'_>,
        event: Result<Event, super::InputError>,
    ) -> bool {
        if !batch.push(event) {
            return false;
        }
        self.note_flush_block(batch);
        true
    }

    fn decode_key(
        &mut self,
        key: crossterm_winapi::KeyEventRecord,
        events: &mut Vec<Event>,
        batch: &mut super::batch::Batch<'_>,
    ) -> bool {
        let modifiers = console_modifiers(key.control_key_state);
        let special = special_key(key.virtual_key_code, modifiers);
        for _ in 0..self
            .interrupt
            .presses(key.u_char, key.virtual_key_code, key.repeat_count)
        {
            if let Some(code) = special {
                events.push(Event::Key(KeyEvent::new(code, modifiers)));
                continue;
            }
            let unit = key.u_char;
            if unit == 0 {
                continue;
            }
            if (0xd800..=0xdbff).contains(&unit) {
                self.high = Some(unit);
                continue;
            }
            let ch = if let Some(first) = self.high.take() {
                char::decode_utf16([first, unit])
                    .next()
                    .and_then(Result::ok)
            } else {
                char::from_u32(u32::from(unit))
            };
            let Some(ch) = ch else {
                if !self.push_event(batch, Err(super::InputError::InvalidUtf16)) {
                    return false;
                }
                continue;
            };
            let mut buffer = [0; 4];
            let vt = self.parser.feed(
                ch.encode_utf8(&mut buffer).as_bytes(),
                self.started.elapsed(),
            );
            for event in vt {
                if !self.push_event(batch, event.map_err(super::InputError::from)) {
                    return false;
                }
            }
        }
        true
    }
}

fn special_key(virtual_key_code: u16, modifiers: KeyModifiers) -> Option<KeyCode> {
    match virtual_key_code {
        13 if modifiers.contains(KeyModifiers::SHIFT) => Some(KeyCode::Enter),
        33 => Some(KeyCode::PageUp),
        34 => Some(KeyCode::PageDown),
        35 => Some(KeyCode::End),
        36 => Some(KeyCode::Home),
        37 => Some(KeyCode::Left),
        38 => Some(KeyCode::Up),
        39 => Some(KeyCode::Right),
        40 => Some(KeyCode::Down),
        46 => Some(KeyCode::Delete),
        code => crate::record_input::function_key(code),
    }
}

fn console_modifiers(state: crossterm_winapi::ControlKeyState) -> KeyModifiers {
    let mut modifiers = KeyModifiers::NONE;
    if state.has_state(0x0010) {
        modifiers |= KeyModifiers::SHIFT;
    }
    if state.has_state(0x0003) {
        modifiers |= KeyModifiers::ALT;
    }
    if state.has_state(0x000c) {
        modifiers |= KeyModifiers::CONTROL;
    }
    modifiers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_physical_control_c_is_one_press_however_windows_reports_it() {
        let mut interrupt = Interrupt::default();
        assert_eq!(interrupt.presses(0x03, 0x43, 3), 1, "a repeat count");
        interrupt.release(0x43);
        let mut presses =
            |code| -> Vec<u16> { (0..3).map(|_| interrupt.presses(0x03, code, 3)).collect() };
        assert_eq!(presses(0x43), [1, 0, 0], "key-downs before any key-up");
        assert_eq!(presses(0), [1, 1, 1], "VT records are presses of their own");
        interrupt.release(0x11);
        assert_eq!(
            interrupt.presses(0x03, 0x43, 1),
            1,
            "a second physical press"
        );
        assert_eq!(interrupt.presses(97, 0x41, 3), 3, "other keys repeat");
    }

    #[test]
    #[ignore = "requires an interactive Windows input console; native workers redirect stdin"]
    fn output_loss_still_restores_raw_input_and_native_flags() -> crate::test_support::Result {
        let console = ConsoleMode::from(Handle::new(HandleType::InputHandle)?);
        let original = console.mode()?;
        let access = crate::console::Access::default();
        let mut output = Vec::new();
        {
            let _mode = Mode::enter()?;
            let _restore = crate::console::Restore::new(&access, &mut output);
            crossterm::terminal::enable_raw_mode()?;
            access.close();
        }
        assert!(output.is_empty());
        assert_eq!(console.mode()?, original);
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows input console; native workers redirect stdin"]
    fn native_mode_restores_original_flags() -> crate::test_support::Result {
        let console =
            ConsoleMode::from(Handle::new(HandleType::InputHandle).map_err(|e| e.to_string())?);
        let original = console.mode().map_err(|e| e.to_string())?;
        {
            let _mode = Mode::enter()?;
            crossterm::terminal::enable_raw_mode().map_err(|e| e.to_string())?;
            let active = console.mode().map_err(|e| e.to_string())?;
            assert_eq!(active & 0x0298, 0x0298, "VT, mouse and resize input flags");
            assert_eq!(active & 0x0047, 0, "raw input with quick edit disabled");
            crossterm::terminal::disable_raw_mode().map_err(|e| e.to_string())?;
        }
        assert_eq!(console.mode().map_err(|e| e.to_string())?, original);
        Ok(())
    }
}
