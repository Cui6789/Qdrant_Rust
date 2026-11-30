//! Shared state for the dashboard server.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use kb_core::config::ProviderKind;
use kb_core::namespace::CollectionScope;
use kb_core::service::KnowledgeBaseService;
use kb_core::store::QdrantStore;
use kb_dashboard_types::{EmbeddingStatus, PipelineJob, PipelineResult};
use uuid::Uuid;

use crate::AccessContext;

/// Default number of Qdrant points scanned when building the document list.
pub const DEFAULT_DOC_SCAN_LIMIT: u32 = 2_000;
/// Hard upper bound accepted from the UI.
pub const MAX_DOC_SCAN_LIMIT: u32 = 10_000;
/// Number of recent ingestion jobs kept in memory.
const MAX_JOBS: usize = 40;

type CurrentService = dyn Fn() -> (Arc<KnowledgeBaseService>, ProviderKind) + Send + Sync;

/// Everything an HTTP handler needs.
#[derive(Clone)]
pub struct AppState {
    pub store: Arc<QdrantStore>,
    pub qdrant_url: String,
    current_service: Arc<CurrentService>,
    pub jobs: Arc<Mutex<JobStore>>,
    pub started_instant: Instant,
    pub started_at: DateTime<Utc>,
    pub version: String,
}

impl AppState {
    /// Uses the knowledge-base service snapshot supplied by the host on each request.
    pub fn new(
        store: Arc<QdrantStore>,
        qdrant_url: String,
        current_service: impl Fn() -> (Arc<KnowledgeBaseService>, ProviderKind) + Send + Sync + 'static,
    ) -> Self {
        Self {
            store,
            qdrant_url,
            current_service: Arc::new(current_service),
            jobs: Arc::new(Mutex::new(JobStore::default())),
            started_instant: Instant::now(),
            started_at: Utc::now(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn embedding_status(&self) -> EmbeddingStatus {
        let (service, kind) = (self.current_service)();
        let embedder = service.embedder();
        EmbeddingStatus {
            configured: true,
            kind: Some(kind.as_str().into()),
            model: Some(embedder.model_id().into()),
            dimension: Some(embedder.dimension()),
        }
    }

    pub fn service(&self) -> Arc<KnowledgeBaseService> {
        (self.current_service)().0
    }
}

/// In-memory registry of ingestion jobs, bounded to the newest [`MAX_JOBS`].
#[derive(Default)]
pub struct JobStore {
    jobs: HashMap<String, JobRecord>,
    order: Vec<String>,
}

struct JobRecord {
    job: PipelineJob,
    actor_id: Uuid,
    scope: CollectionScope,
}

impl JobStore {
    /// Inserts a caller-owned job and evicts the oldest entries beyond the
    /// retention bound.
    pub fn insert(&mut self, job: PipelineJob, access: &AccessContext) {
        let id = job.id.clone();
        self.jobs.insert(
            id.clone(),
            JobRecord {
                job,
                actor_id: access.actor_id,
                scope: access.scope.clone(),
            },
        );
        self.order.push(id);
        while self.order.len() > MAX_JOBS {
            let oldest = self.order.remove(0);
            self.jobs.remove(&oldest);
        }
    }

    /// Returns a job only to the caller and scope that created it.
    pub fn get_for(&self, id: &str, access: &AccessContext) -> Option<PipelineJob> {
        let record = self.jobs.get(id)?;
        (record.actor_id == access.actor_id && record.scope == access.scope)
            .then(|| record.job.clone())
    }

    /// Mutates a job in place if it still exists.
    pub fn update(&mut self, id: &str, mutate: impl FnOnce(&mut PipelineJob)) {
        if let Some(record) = self.jobs.get_mut(id) {
            mutate(&mut record.job);
        }
    }

    /// Stores the successful result and marks the job as finished.
    pub fn finish_success(&mut self, id: &str, result: PipelineResult, finished_at: String) {
        self.update(id, |job| {
            job.status = kb_dashboard_types::JobStatus::Succeeded;
            job.finished_at = Some(finished_at);
            job.result = Some(result);
            job.error = None;
        });
    }

    /// Stores a failure message and marks the job as finished.
    pub fn finish_failure(&mut self, id: &str, error: String, finished_at: String) {
        self.update(id, |job| {
            job.status = kb_dashboard_types::JobStatus::Failed;
            job.finished_at = Some(finished_at);
            job.error = Some(error);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kb_dashboard_types::{JobStatus, PipelineJob};

    fn job(id: &str) -> PipelineJob {
        PipelineJob {
            id: id.to_string(),
            status: JobStatus::Queued,
            collection: "reports".to_string(),
            doc_id_hint: None,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: None,
            events: Vec::new(),
            result: None,
            error: None,
        }
    }

    fn access(actor_id: Uuid, scope: CollectionScope) -> AccessContext {
        AccessContext { scope, actor_id }
    }

    #[test]
    fn pipeline_jobs_require_both_the_original_actor_and_scope() {
        let actor = Uuid::new_v4();
        let other_actor = Uuid::new_v4();
        let scope = CollectionScope::personal(actor);
        let owner = access(actor, scope.clone());
        let mut jobs = JobStore::default();
        jobs.insert(job("job-1"), &owner);

        assert!(jobs.get_for("job-1", &owner).is_some());
        assert!(jobs.get_for("job-1", &access(other_actor, scope)).is_none());
        assert!(jobs
            .get_for("job-1", &access(actor, CollectionScope::department(actor)),)
            .is_none());
        assert!(jobs.get_for("missing", &owner).is_none());
    }
}
