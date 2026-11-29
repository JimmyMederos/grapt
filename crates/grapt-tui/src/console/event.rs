//! OS console event and intent vocabulary, platform-split by native signal/control model.

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    ControlC,
    Break,
    Close,
    Logoff,
    Shutdown,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `SIGHUP`: the terminal that owned the seat went away.
    Hangup,
    /// `SIGTERM`: a service manager asked the seat to stop.
    Terminate,
    /// `SIGINT`: a signal rather than a key, kept from being fatal by accident.
    SignalInterrupt,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Intent {
    Interrupt,
    Close,
}

impl Event {
    pub fn intent(self) -> Intent {
        match self {
            #[cfg(windows)]
            Self::ControlC | Self::Break => Intent::Interrupt,
            #[cfg(windows)]
            Self::Close | Self::Logoff | Self::Shutdown => Intent::Close,
            // A closed terminal or a service shutdown is a deliberate close: the
            // seat is going away, so the turn must stop at once rather than be
            // left running with no window until its grace expires.
            #[cfg(unix)]
            Self::Hangup | Self::Terminate => Intent::Close,
            #[cfg(unix)]
            Self::SignalInterrupt => Intent::Interrupt,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn console_events_distinguish_interrupt_from_unavoidable_exit() {
        for event in [Event::ControlC, Event::Break] {
            assert_eq!(event.intent(), Intent::Interrupt);
        }
        for event in [Event::Close, Event::Logoff, Event::Shutdown] {
            assert_eq!(event.intent(), Intent::Close);
        }
    }

    /// A terminal that goes away is the Unix form of a console close, so it must
    /// take the close path rather than kill the process and strand its turn.
    #[cfg(unix)]
    #[test]
    fn unix_termination_signals_close_deliberately() {
        for event in [Event::Hangup, Event::Terminate] {
            assert_eq!(event.intent(), Intent::Close);
        }
        assert_eq!(Event::SignalInterrupt.intent(), Intent::Interrupt);
    }
}
