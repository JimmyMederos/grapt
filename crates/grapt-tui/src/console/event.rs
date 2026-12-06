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
    /// The seat must stop. `terminal_kept` says whether the terminal outlives
    /// it: when it does, it must be handed back restored; when the console
    /// itself is going away, nothing may write to it again.
    Close {
        terminal_kept: bool,
    },
}

impl Event {
    pub fn intent(self) -> Intent {
        match self {
            #[cfg(windows)]
            Self::ControlC | Self::Break => Intent::Interrupt,
            #[cfg(windows)]
            Self::Close | Self::Logoff | Self::Shutdown => Intent::Close {
                terminal_kept: false,
            },
            // A closed terminal or a service shutdown is a deliberate close: the
            // seat is going away, so the turn must stop at once rather than be
            // left running with no window until its grace expires. Only a
            // hangup takes the terminal with it; after a termination the user's
            // shell is still there and needs its modes back.
            #[cfg(unix)]
            Self::Hangup => Intent::Close {
                terminal_kept: false,
            },
            #[cfg(unix)]
            Self::Terminate => Intent::Close {
                terminal_kept: true,
            },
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
            assert_eq!(
                event.intent(),
                Intent::Close {
                    terminal_kept: false
                }
            );
        }
    }

    /// A terminal that goes away is the Unix form of a console close, so it must
    /// take the close path rather than kill the process and strand its turn.
    #[cfg(unix)]
    #[test]
    fn unix_termination_signals_close_deliberately() {
        assert_eq!(
            Event::Hangup.intent(),
            Intent::Close {
                terminal_kept: false
            }
        );
        assert_eq!(
            Event::Terminate.intent(),
            Intent::Close {
                terminal_kept: true
            }
        );
        assert_eq!(Event::SignalInterrupt.intent(), Intent::Interrupt);
    }
}
