//! Transport-independent provisioning lifecycle; keep each instance on its backend worker.
use crate::protocol::{
    EndMessage, Identifier, IdentifierMessage, MAX_FIELD_BYTES, MAX_STATE_BYTES, ServerMessage,
    StartMessage, decode_binary, parse_message,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::fmt;

/// Backends must bound execution and clean up partial starts on error.
/// No Send/Sync requirement: an emulator may be confined to its creating worker.
pub trait ProvisioningContext {
    type Error;
    /// Starts a backend exchange and returns its CPIM payload.
    ///
    /// # Errors
    /// Returns a backend error if provisioning cannot start; implementations must clean up partial starts.
    fn start(&mut self, spim: &[u8]) -> Result<Vec<u8>, Self::Error>;
    /// Completes the exchange and returns the resulting restorable state.
    ///
    /// # Errors
    /// Returns a backend error if completion, routing, or state export fails; pending handles must remain cancellable.
    fn finish(
        &mut self,
        ptm: &[u8],
        tk: &[u8],
        routing: Option<u64>,
    ) -> Result<Vec<u8>, Self::Error>;
    /// Must release a pending handle even after finish fails. Must not panic.
    fn cancel(&mut self);
}

enum Step {
    Start,
    End,
}

enum Phase<B> {
    Identifier,
    Active(B, Step),
    Closed,
}

pub struct Session<B: ProvisioningContext> {
    phase: Phase<B>,
}

impl<B: ProvisioningContext> fmt::Debug for Session<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let phase = match self.phase {
            Phase::Identifier => "Identifier",
            Phase::Active(_, Step::Start) => "Start",
            Phase::Active(_, Step::End) => "End",
            Phase::Closed => "Closed",
        };
        f.debug_struct("Session")
            .field("phase", &format_args!("{phase}"))
            .field(
                "pending",
                &matches!(self.phase, Phase::Active(_, Step::End)),
            )
            .finish_non_exhaustive()
    }
}

impl<B: ProvisioningContext> Default for Session<B> {
    fn default() -> Self {
        Self {
            phase: Phase::Identifier,
        }
    }
}

fn reply_value(message: ServerMessage<'_>) -> Value {
    serde_json::to_value(message).expect("ServerMessage serializes")
}

impl<B: ProvisioningContext> Session<B> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn initial_message() -> Value {
        reply_value(ServerMessage::GiveIdentifier)
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        matches!(self.phase, Phase::Closed)
    }

    /// `create` is called exactly once, after a valid identifier, on the backend worker.
    /// A closed session never calls backend operations again.
    pub fn receive<F, E>(&mut self, bytes: &[u8], create: F) -> Option<Value>
    where
        F: FnOnce(Identifier) -> Result<B, E>,
    {
        let start_error = |message| ServerMessage::StartProvisioningError { message };
        let end_error = |message| ServerMessage::EndProvisioningError { message };
        let encoded;
        let reply = match &mut self.phase {
            Phase::Closed => return None,
            Phase::Identifier => {
                let Ok(id) = parse_message::<IdentifierMessage>(bytes)
                    .and_then(|m| Identifier::decode(&m.identifier))
                else {
                    return self.fail(ServerMessage::InvalidIdentifier);
                };
                let Ok(backend) = create(id) else {
                    return self.fail(start_error("backend initialization failed"));
                };
                self.phase = Phase::Active(backend, Step::Start);
                ServerMessage::GiveStartProvisioningData
            }
            Phase::Active(backend, step @ Step::Start) => {
                let Ok(spim) = parse_message::<StartMessage>(bytes)
                    .and_then(|m| decode_binary(&m.spim, MAX_FIELD_BYTES))
                else {
                    return self.fail(start_error("invalid provisioning data"));
                };
                let Ok(cpim) = backend.start(&spim) else {
                    return self.fail(start_error("start provisioning failed"));
                };
                // A successful start needs cancellation even if its output is invalid.
                *step = Step::End;
                if cpim.is_empty() || cpim.len() > MAX_STATE_BYTES {
                    return self.fail(start_error("invalid backend output"));
                }
                encoded = STANDARD.encode(cpim);
                ServerMessage::GiveEndProvisioningData { cpim: &encoded }
            }
            Phase::Active(backend, Step::End) => {
                let Ok((ptm, tk, routing)) = parse_message::<EndMessage>(bytes).and_then(|m| {
                    Ok((
                        decode_binary(&m.ptm, MAX_FIELD_BYTES)?,
                        decode_binary(&m.tk, MAX_FIELD_BYTES)?,
                        m.routing,
                    ))
                }) else {
                    return self.fail(end_error("invalid provisioning data"));
                };
                let Ok(state) = backend.finish(&ptm, &tk, routing) else {
                    return self.fail(end_error("end provisioning failed"));
                };
                // Finish consumes the native handle before state validation.
                self.phase = Phase::Closed;
                if state.is_empty() || state.len() > MAX_STATE_BYTES {
                    return Some(reply_value(end_error("invalid backend output")));
                }
                encoded = STANDARD.encode(state);
                ServerMessage::ProvisioningSuccess { adi_pb: &encoded }
            }
        };
        Some(reply_value(reply))
    }

    pub fn timeout(&mut self) -> Option<Value> {
        if self.is_closed() {
            return None;
        }
        self.fail(ServerMessage::Timeout)
    }

    /// Called on disconnect/shutdown; Drop is a final guard for all exit paths.
    pub fn close(&mut self) {
        if let Phase::Active(mut backend, Step::End) =
            std::mem::replace(&mut self.phase, Phase::Closed)
        {
            backend.cancel();
        }
    }

    fn fail(&mut self, message: ServerMessage<'_>) -> Option<Value> {
        self.close();
        Some(reply_value(message))
    }
}

impl<B: ProvisioningContext> Drop for Session<B> {
    fn drop(&mut self) {
        self.close();
    }
}
