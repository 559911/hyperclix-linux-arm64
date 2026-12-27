//! Inbound Physical, Logical and data dispatch.
mod logical;
mod physical;

use super::PhysicalActor;
use crate::Result;

impl PhysicalActor {
    pub(super) async fn receive(&mut self, message: &[u8], physical_id: u8) -> Result<()> {
        // Malformed frames from the network must be dropped, not propagated up
        // to the session loop where a single bad packet would tear down the
        // whole Physical session. Decode errors are logged and ignored; errors
        // raised while *handling* a well-formed frame still propagate.
        let (mesh_kind, _data) = match crate::protocol::wire::unmesh(message) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(target: "session", "[session] dropping malformed mesh frame: {err:#}");
                return Ok(());
            }
        };
        match mesh_kind {
            1 => {
                let Ok(frame) = crate::protocol::messages::lyra::PhysicalFrame::decode(message)
                else {
                    tracing::warn!(target: "session", "[session] dropping malformed PhysicalFrame");
                    return Ok(());
                };
                self.receive_physical(frame, physical_id).await
            }
            2 => {
                let Ok(frame) = crate::protocol::messages::lyra::LogicalEnvelope::decode(message)
                else {
                    tracing::warn!(target: "session", "[session] dropping malformed LogicalEnvelope");
                    return Ok(());
                };
                self.receive_logical(frame, physical_id).await
            }
            4 | 5 => {
                let Ok(frame) = crate::protocol::messages::data::DataFrame::decode(message) else {
                    tracing::warn!(target: "session", "[session] dropping malformed DataFrame");
                    return Ok(());
                };
                self.receive_data(frame, physical_id).await
            }
            _ => Ok(()),
        }
    }
}
