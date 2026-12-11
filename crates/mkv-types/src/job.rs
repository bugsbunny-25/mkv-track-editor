use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobId(pub String);

impl JobId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}

impl Default for JobId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobProgress {
    pub phase: JobPhase,
    /// 0-100. Only meaningful while `phase == Running`.
    pub percent: u8,
    pub message: Option<String>,
    /// Set on the terminal `Succeeded` event. The web client only receives
    /// job results via this SSE stream (no separate "get outcome" call), so
    /// the terminal progress event carries everything needed to build a
    /// `JobOutcome`.
    pub output_path: Option<String>,
    /// Set on the terminal `Succeeded` event when the output *is* the source
    /// (an in-place metadata edit): the source must then never be deleted.
    #[serde(default)]
    pub in_place: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobOutcome {
    pub output_path: String,
    /// The job edited its source in place, so the output is the source.
    #[serde(default)]
    pub in_place: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_from_a_server_without_in_place_reads_as_not_in_place() {
        // An older server (or a cached web client talking to a newer one)
        // doesn't send `in_place`: it must default to false, never fail.
        let json = r#"{"phase":"succeeded","percent":100,"message":null,"output_path":"/out/a.mkv"}"#;
        let progress: JobProgress = serde_json::from_str(json).unwrap();
        assert!(!progress.in_place);
        assert_eq!(progress.output_path.as_deref(), Some("/out/a.mkv"));

        let round_trip: JobProgress =
            serde_json::from_str(&serde_json::to_string(&JobProgress { in_place: true, ..progress }).unwrap()).unwrap();
        assert!(round_trip.in_place);
    }
}
