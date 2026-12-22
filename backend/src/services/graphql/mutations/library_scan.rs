use async_graphql::{Context, Enum, InputObject, Object, SimpleObject};
use serde::Deserialize;

use super::authorized_media_file;
use crate::services::graphql::auth::AuthExt;
use crate::services::graphql::policy::AppFieldPolicy;
use crate::services::library_scan::{MatchMethod, MatchRequest, MatchWantedPolicy};
use crate::services::ollama::OllamaParsedHint;
use crate::services::protected_actions::ProtectedAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
#[graphql(name = "MatchMethod")]
pub enum MatchMethodGql {
    Filename,
    Metadata,
    Ollama,
}

impl From<MatchMethodGql> for MatchMethod {
    fn from(value: MatchMethodGql) -> Self {
        match value {
            MatchMethodGql::Filename => MatchMethod::Filename,
            MatchMethodGql::Metadata => MatchMethod::Metadata,
            MatchMethodGql::Ollama => MatchMethod::Ollama,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
#[graphql(name = "MatchWantedPolicy")]
pub enum MatchWantedPolicyGql {
    PreferWanted,
    WantedOnly,
    All,
}

impl From<MatchWantedPolicyGql> for MatchWantedPolicy {
    fn from(value: MatchWantedPolicyGql) -> Self {
        match value {
            MatchWantedPolicyGql::PreferWanted => MatchWantedPolicy::PreferWanted,
            MatchWantedPolicyGql::WantedOnly => MatchWantedPolicy::WantedOnly,
            MatchWantedPolicyGql::All => MatchWantedPolicy::All,
        }
    }
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "MatchMediaFileInput")]
#[graphql(rename_fields = "camelCase")]
pub struct MatchMediaFileInput {
    pub media_file_id: String,
    pub library_id: Option<String>,
    pub episode_id: Option<String>,
    pub movie_id: Option<String>,
    pub track_id: Option<String>,
    pub chapter_id: Option<String>,
    pub methods: Option<Vec<MatchMethodGql>>,
    pub force: Option<bool>,
    pub auto_match: Option<bool>,
    pub candidate_limit: Option<i32>,
    pub allow_provider_fallback: Option<bool>,
    pub wanted_policy: Option<MatchWantedPolicyGql>,
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "OrganizeMediaFileInput")]
#[graphql(rename_fields = "camelCase")]
pub struct OrganizeMediaFileInput {
    pub media_file_id: String,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "ScanLibraryResult")]
#[graphql(rename_fields = "camelCase")]
pub struct ScanLibraryResult {
    pub success: bool,
    pub status: String,
    pub message: Option<String>,
    pub scan_run_id: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "AnalyzeMediaFileResult")]
#[graphql(rename_fields = "camelCase")]
pub struct AnalyzeMediaFileResult {
    pub success: bool,
    pub queued: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "ScanIssueActionResult")]
#[graphql(rename_fields = "camelCase")]
pub struct ScanIssueActionResult {
    pub success: bool,
    pub queued: bool,
    pub message: String,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "TrashDuplicateResult")]
#[graphql(rename_fields = "camelCase")]
pub struct TrashDuplicateResult {
    pub success: bool,
    pub message: String,
    pub old_path: Option<String>,
    pub trash_path: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "TestTmdbConnectionInput")]
#[graphql(rename_fields = "camelCase")]
pub struct TestTmdbConnectionInput {
    pub api_key: String,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "TestTmdbConnectionResult")]
#[graphql(rename_fields = "camelCase")]
pub struct TestTmdbConnectionResult {
    pub success: bool,
    pub message: String,
    pub correlation_id: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "MatchCandidate")]
#[graphql(rename_fields = "camelCase")]
pub struct MatchCandidateGql {
    pub target_type: String,
    pub target_id: String,
    pub target_name: Option<String>,
    pub score: f64,
    pub reason: Option<String>,
    pub wanted: Option<bool>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "MatchMediaFileResult")]
#[graphql(rename_fields = "camelCase")]
pub struct MatchMediaFileResult {
    pub success: bool,
    pub auto_matched: bool,
    pub already_matched: bool,
    pub matched_type: Option<String>,
    pub matched_id: Option<String>,
    pub confidence: f64,
    pub reason: Option<String>,
    pub candidates: Vec<MatchCandidateGql>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "UnmatchMediaFileResult")]
#[graphql(rename_fields = "camelCase")]
pub struct UnmatchMediaFileResult {
    pub success: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "DeleteMediaFileFromDiskResult")]
#[graphql(rename_fields = "camelCase")]
pub struct DeleteMediaFileFromDiskResult {
    pub success: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "OrganizeMediaFileResult")]
#[graphql(rename_fields = "camelCase")]
pub struct OrganizeMediaFileResult {
    pub success: bool,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "TestOllamaConnectionInput")]
#[graphql(rename_fields = "camelCase")]
pub struct TestOllamaConnectionInput {
    pub ollama_url: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "OllamaConnectionResult")]
#[graphql(rename_fields = "camelCase")]
pub struct OllamaConnectionResult {
    pub success: bool,
    pub models: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "SendTestEmailResult", rename_fields = "camelCase")]
pub struct SendTestEmailResult {
    /// Where it went; null when it was not sent.
    pub sent_to: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, InputObject)]
#[graphql(name = "TestLlmParserInput")]
#[graphql(rename_fields = "camelCase")]
pub struct TestLlmParserInput {
    pub filename: String,
    pub library_type: String,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "LlmParsedHintResult")]
#[graphql(rename_fields = "camelCase")]
pub struct LlmParsedHintResult {
    pub title: Option<String>,
    pub year: Option<i32>,
    pub show_title: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<String>,
    pub author: Option<String>,
    pub book: Option<String>,
    pub chapter: Option<String>,
    pub confidence: Option<f64>,
    pub match_source: Option<String>,
}

impl LlmParsedHintResult {
    fn from_hint(hint: OllamaParsedHint, library_type: &str) -> Self {
        let match_source = hint.to_match_source(library_type);
        Self {
            title: hint.title,
            year: hint.year,
            show_title: hint.show_name,
            season: hint.season,
            episode: hint.episode,
            artist: hint.artist_name,
            album: hint.album_name,
            track: hint.track_title,
            author: hint.author_name,
            book: hint.audiobook_title,
            chapter: hint.chapter_title,
            confidence: hint.confidence,
            match_source,
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(name = "LlmParserTestResult")]
#[graphql(rename_fields = "camelCase")]
pub struct LlmParserTestResult {
    pub success: bool,
    pub regex_result: Option<String>,
    pub llm_result: Option<LlmParsedHintResult>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaModelTag>,
}

#[derive(Debug, Deserialize)]
struct OllamaModelTag {
    name: String,
}

#[derive(Default)]
pub struct LibraryScanMutations;

#[graphql_orm::graphql_orm_root_fields]
#[Object]
impl LibraryScanMutations {
    async fn apply_series_match(
        &self,
        ctx: &Context<'_>,
        file_id: String,
        show_id: String,
        rows: Vec<crate::services::library_scan::series_match::Selection>,
        remember_folder_revision: Option<String>,
        numbering: Option<crate::services::library_scan::numbering::NumberingOptions>,
    ) -> async_graphql::Result<Vec<crate::services::library_scan::series_match::Outcome>> {
        crate::services::library_scan::series_match::apply(
            ctx,
            file_id,
            show_id,
            rows,
            remember_folder_revision,
            numbering,
        )
        .await
    }
    #[graphql(name = "testTmdbConnection")]
    async fn test_tmdb_connection(
        &self,
        ctx: &Context<'_>,
        input: TestTmdbConnectionInput,
    ) -> async_graphql::Result<TestTmdbConnectionResult> {
        ctx.require_admin()?;
        let key = input.api_key.trim();
        if key.is_empty() {
            return Ok(TestTmdbConnectionResult {
                success: false,
                message: "Enter a TMDB API key before testing.".to_string(),
                correlation_id: None,
            });
        }
        let client = crate::services::metadata::tmdb::TmdbClient::new(key.to_string());
        match client.search_movies("The Matrix", Some(1999)).await {
            Ok(_) => Ok(TestTmdbConnectionResult {
                success: true,
                message: "TMDB accepted the key and responded successfully.".to_string(),
                correlation_id: None,
            }),
            Err(error) => {
                let correlation_id = uuid::Uuid::new_v4().to_string();
                tracing::warn!(
                    correlation_id,
                    error = %error,
                    "TMDB connection test failed"
                );
                Ok(TestTmdbConnectionResult {
                    success: false,
                    message:
                        "TMDB did not accept the key or could not be reached. Check the key and network."
                            .to_string(),
                    correlation_id: Some(correlation_id),
                })
            }
        }
    }

    #[graphql(name = "scanLibrary")]
    async fn scan_library(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "id")] id: String,
    ) -> async_graphql::Result<ScanLibraryResult> {
        ctx.require_admin()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        match scan_service.queue_scan(&id).await {
            Ok(outcome) => Ok(ScanLibraryResult {
                success: true,
                status: if outcome.queued {
                    "queued".to_string()
                } else {
                    "already_scanning".to_string()
                },
                message: Some(if outcome.queued {
                    "Library scan queued".to_string()
                } else {
                    "Library is already scanning".to_string()
                }),
                scan_run_id: outcome.scan_run_id,
            }),
            Err(error) => {
                tracing::error!(library_id = %id, error = %error, "Failed to queue library scan");
                Ok(ScanLibraryResult {
                    success: false,
                    status: "error".to_string(),
                    message: Some(
                        "The library scan could not be queued. Review server health and retry."
                            .to_string(),
                    ),
                    scan_run_id: None,
                })
            }
        }
    }

    #[graphql(name = "analyzeMediaFile")]
    async fn analyze_media_file(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "mediaFileId")] media_file_id: String,
        #[graphql(name = "path")] path: String,
    ) -> async_graphql::Result<AnalyzeMediaFileResult> {
        ctx.require_admin()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        match scan_service.queue_analyze_job(&media_file_id, &path).await {
            Ok(queued) => Ok(AnalyzeMediaFileResult {
                success: true,
                queued,
                message: Some(if queued {
                    "Analysis job queued".to_string()
                } else {
                    "Analysis already queued".to_string()
                }),
            }),
            Err(e) => Ok(AnalyzeMediaFileResult {
                success: false,
                queued: false,
                message: Some(e.to_string()),
            }),
        }
    }

    #[graphql(name = "retryScanIssue")]
    async fn retry_scan_issue(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "issueId")] issue_id: String,
    ) -> async_graphql::Result<ScanIssueActionResult> {
        ctx.require_admin()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;
        match scan_service.retry_analysis_issue(&issue_id).await {
            Ok(queued) => Ok(ScanIssueActionResult {
                success: true,
                queued,
                message: if queued {
                    "Analysis retry queued.".to_string()
                } else {
                    "Analysis is already queued or the file is already analyzed.".to_string()
                },
            }),
            Err(error) => {
                tracing::warn!(
                    scan_issue_id = %issue_id,
                    error = %error,
                    "Failed to retry scan issue"
                );
                Ok(ScanIssueActionResult {
                    success: false,
                    queued: false,
                    message: "The analysis retry could not be queued. Review server health and the issue details.".to_string(),
                })
            }
        }
    }

    /// Settle every open duplicate in a library: keep the copy each pair's title plays and move the
    /// other to the library's recoverable trash. Pairs both played by titles stay open.
    #[graphql(name = "settleDuplicateScanIssues")]
    async fn settle_duplicate_scan_issues(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "libraryId")] library_id: String,
        #[graphql(
            name = "verification",
            desc = "From `confirmProtectedAction` for `SETTLE_DUPLICATES` on this library."
        )]
        verification: Option<String>,
    ) -> async_graphql::Result<ScanIssueActionResult> {
        ctx.require_admin()?;
        // Checked again now: more open duplicates than were confirmed needs a new verification.
        let db = ctx.data::<crate::db::Database>()?;
        let open = super::protected_actions::open_duplicate_count(db, &library_id).await?;
        super::protected_actions::require_verification(
            ctx,
            ProtectedAction::SettleDuplicates,
            &library_id,
            Some(open),
            verification.as_deref(),
        )
        .await?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;
        Ok(match scan_service.settle_duplicates(&library_id).await {
            Ok(outcome) => ScanIssueActionResult {
                success: true,
                queued: false,
                message: settlement_message(outcome),
            },
            Err(error) => {
                tracing::warn!(library_id = %library_id, error = %error, "Failed to settle duplicates");
                ScanIssueActionResult {
                    success: false,
                    queued: false,
                    message:
                        "The duplicates could not be settled. Review server logs and try again."
                            .to_string(),
                }
            }
        })
    }

    #[graphql(name = "trashDuplicateScanIssue")]
    async fn trash_duplicate_scan_issue(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "issueId")] issue_id: String,
        #[graphql(
            name = "keep",
            desc = "`keeper` (the default) keeps the copy the scan chose, `duplicate` keeps this issue's file, `best` keeps whichever a title plays."
        )]
        keep: Option<String>,
        #[graphql(
            name = "verification",
            desc = "From `confirmProtectedAction` for `TRASH_DUPLICATE` naming this issue."
        )]
        verification: Option<String>,
    ) -> async_graphql::Result<TrashDuplicateResult> {
        ctx.require_admin()?;
        let keep = match keep.as_deref() {
            None | Some("keeper") => crate::services::library_scan::DuplicateKeep::Keeper,
            Some("duplicate") => crate::services::library_scan::DuplicateKeep::Duplicate,
            Some("best") => crate::services::library_scan::DuplicateKeep::Best,
            Some(other) => {
                return Err(async_graphql::Error::new(format!(
                    "keep must be keeper, duplicate or best, not '{other}'"
                )));
            }
        };
        let db = ctx.data::<crate::db::Database>()?;
        if !super::protected_actions::open_duplicate_issue(db, &issue_id).await? {
            return Err(crate::services::graphql::error::public_error(
                crate::services::graphql::error::CONFLICT_CODE,
                "Duplicate issue not found or already settled",
            ));
        }
        super::protected_actions::require_verification(
            ctx,
            ProtectedAction::TrashDuplicate,
            &issue_id,
            None,
            verification.as_deref(),
        )
        .await?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;
        match scan_service
            .trash_duplicate_issue_keeping(&issue_id, keep)
            .await
        {
            Ok(result) => Ok(TrashDuplicateResult {
                success: true,
                message: match &result.no_longer_duplicate {
                    Some(reason) => format!(
                        "No longer a duplicate: {reason}. The issue is closed and nothing was moved."
                    ),
                    None => "The other copy was moved to recoverable library trash.".to_string(),
                },
                old_path: Some(result.old_path),
                trash_path: result.trash_path,
            }),
            Err(error) => {
                tracing::warn!(
                    scan_issue_id = %issue_id,
                    error = %error,
                    "Failed to move duplicate scan issue to trash"
                );
                let message = if error.to_string()
                    == crate::services::library_scan::BOTH_COPIES_IN_USE
                {
                    format!("{}.", crate::services::library_scan::BOTH_COPIES_IN_USE)
                } else {
                    "The duplicate was not changed. Rescan it and review server logs before retrying.".to_string()
                };
                Ok(TrashDuplicateResult {
                    success: false,
                    message,
                    old_path: None,
                    trash_path: None,
                })
            }
        }
    }

    #[graphql(name = "matchMediaFile")]
    async fn match_media_file(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: MatchMediaFileInput,
    ) -> async_graphql::Result<MatchMediaFileResult> {
        let auth_user = ctx.require_member()?.clone();
        authorized_media_file(ctx, &input.media_file_id).await?;
        // The targets come from the caller too: a member's file can only link to their own titles.
        if !auth_user.is_admin() {
            let db = ctx.data::<crate::db::Database>()?;
            for (field, value) in [
                ("libraryId", &input.library_id),
                ("episodeId", &input.episode_id),
                ("movieId", &input.movie_id),
                ("trackId", &input.track_id),
                ("chapterId", &input.chapter_id),
            ] {
                if let Some(value) = value
                    && !AppFieldPolicy::owns_link(db, &auth_user.user_id, field, value).await?
                {
                    return Err(async_graphql::Error::new(
                        "Match target not found or access denied",
                    ));
                }
            }
        }
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        let methods = input
            .methods
            .unwrap_or_default()
            .into_iter()
            .map(MatchMethod::from)
            .collect::<Vec<_>>();

        match scan_service
            .match_media_file(MatchRequest {
                media_file_id: input.media_file_id,
                library_id: input.library_id,
                episode_id: input.episode_id,
                movie_id: input.movie_id,
                track_id: input.track_id,
                chapter_id: input.chapter_id,
                methods,
                requested_by_user_id: Some(auth_user.user_id),
                force: input.force.unwrap_or(false),
                auto_match: input.auto_match.unwrap_or(true),
                candidate_limit: input.candidate_limit.unwrap_or(10).max(0) as usize,
                allow_provider_fallback: input.allow_provider_fallback.unwrap_or(false),
                wanted_policy: input
                    .wanted_policy
                    .map(MatchWantedPolicy::from)
                    .unwrap_or(MatchWantedPolicy::PreferWanted),
            })
            .await
        {
            Ok(result) => Ok(MatchMediaFileResult {
                success: result.success,
                auto_matched: result.auto_matched,
                already_matched: result.already_matched,
                matched_type: result.matched_type,
                matched_id: result.matched_id,
                confidence: result.confidence,
                reason: result.reason,
                candidates: result
                    .candidates
                    .into_iter()
                    .map(|c| MatchCandidateGql {
                        target_type: c.target_type,
                        target_id: c.target_id,
                        target_name: c.target_name,
                        score: c.score,
                        reason: c.reason,
                        wanted: c.wanted,
                    })
                    .collect(),
            }),
            Err(e) => Ok(MatchMediaFileResult {
                success: false,
                auto_matched: false,
                already_matched: false,
                matched_type: None,
                matched_id: None,
                confidence: 0.0,
                reason: Some(e.to_string()),
                candidates: Vec::new(),
            }),
        }
    }

    #[graphql(name = "organizeMediaFile")]
    async fn organize_media_file(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: OrganizeMediaFileInput,
    ) -> async_graphql::Result<OrganizeMediaFileResult> {
        ctx.require_member()?;
        authorized_media_file(ctx, &input.media_file_id).await?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        match scan_service.organize_media_file(&input.media_file_id).await {
            Ok(result) => Ok(OrganizeMediaFileResult {
                success: result.success,
                old_path: result.old_path,
                new_path: result.new_path,
                reason: result.reason,
            }),
            Err(e) => Ok(OrganizeMediaFileResult {
                success: false,
                old_path: None,
                new_path: None,
                reason: Some(e.to_string()),
            }),
        }
    }

    #[graphql(name = "unmatchMediaFile")]
    async fn unmatch_media_file(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "mediaFileId")] media_file_id: String,
    ) -> async_graphql::Result<UnmatchMediaFileResult> {
        let actor = ctx.require_member()?.clone();
        let file = authorized_media_file(ctx, &media_file_id).await?;
        if file.episode_id.is_some() {
            crate::services::library_scan::decisions::unmatch(
                ctx.data::<crate::db::Database>()?,
                actor,
                file,
            )
            .await?;
            return Ok(UnmatchMediaFileResult {
                success: true,
                reason: Some("Media file unmatched".into()),
            });
        }
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        match scan_service.unmatch_media_file(&media_file_id).await {
            Ok(()) => Ok(UnmatchMediaFileResult {
                success: true,
                reason: Some("Media file unmatched".to_string()),
            }),
            Err(e) => Ok(UnmatchMediaFileResult {
                success: false,
                reason: Some(e.to_string()),
            }),
        }
    }

    /// Delete a media file from disk as well as from the library. It cannot be undone, so it
    /// takes an administrator, whoever owns the library, and a recent two-factor verification
    /// of that administrator's session (design.md Q168).
    #[graphql(name = "deleteMediaFileFromDisk")]
    async fn delete_media_file_from_disk(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "mediaFileId")] media_file_id: String,
        #[graphql(
            name = "verification",
            desc = "From `confirmProtectedAction` for `DELETE_MEDIA_FILE_FROM_DISK` naming this file."
        )]
        verification: Option<String>,
    ) -> async_graphql::Result<DeleteMediaFileFromDiskResult> {
        ctx.require_admin()?;
        authorized_media_file(ctx, &media_file_id).await?;
        super::protected_actions::require_verification(
            ctx,
            ProtectedAction::DeleteMediaFileFromDisk,
            &media_file_id,
            None,
            verification.as_deref(),
        )
        .await?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        match scan_service
            .delete_media_file_from_disk(&media_file_id)
            .await
        {
            Ok(()) => Ok(DeleteMediaFileFromDiskResult {
                success: true,
                reason: None,
            }),
            Err(e) => Ok(DeleteMediaFileFromDiskResult {
                success: false,
                reason: Some(format!("{e:#}")),
            }),
        }
    }

    /// Check a Jev key, the one given or the saved one, without saving anything.
    #[graphql(name = "testJevConnection")]
    async fn test_jev_connection(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "apiKey")] api_key: Option<String>,
    ) -> async_graphql::Result<OllamaConnectionResult> {
        ctx.require_admin()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        Ok(
            match crate::services::jev::Jev::test(services, api_key).await {
                Ok(models) => OllamaConnectionResult {
                    success: true,
                    models,
                    error: None,
                },
                Err(error) => OllamaConnectionResult {
                    success: false,
                    models: Vec::new(),
                    error: Some(error.to_string()),
                },
            },
        )
    }

    /// Email the caller, at their account's address, with the key and sender given or the saved
    /// ones. Nothing is saved.
    #[graphql(name = "sendTestEmail")]
    async fn send_test_email(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "apiKey")] api_key: Option<String>,
        sender: Option<String>,
    ) -> async_graphql::Result<SendTestEmailResult> {
        let user_id = ctx.require_admin()?.user_id.clone();
        let db = ctx.data::<crate::db::Database>()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let address = crate::graphql::entities::User::get(db.pool(), &user_id)
            .await?
            .and_then(|user| user.email)
            .map(|email| email.trim().to_string())
            .filter(|email| !email.is_empty());
        let Some(address) = address else {
            return Ok(SendTestEmailResult {
                sent_to: None,
                error: Some("Add an email address to your account first".to_string()),
            });
        };
        Ok(
            match crate::services::email::send_test(services, api_key, sender, &address).await {
                Ok(()) => SendTestEmailResult {
                    sent_to: Some(address),
                    error: None,
                },
                Err(error) => SendTestEmailResult {
                    sent_to: None,
                    error: Some(format!("{error:#}")),
                },
            },
        )
    }

    #[graphql(name = "testOllamaConnection")]
    async fn test_ollama_connection(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: TestOllamaConnectionInput,
    ) -> async_graphql::Result<OllamaConnectionResult> {
        ctx.require_admin()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        let url = match input.ollama_url {
            Some(url) if !url.trim().is_empty() => url,
            _ => scan_service
                .load_ollama_settings("movies")
                .await
                .map(|settings| settings.ollama_url)
                .unwrap_or_else(|_| "http://localhost:11434".to_string()),
        };
        let endpoint = format!("{}/api/tags", url.trim_end_matches('/'));

        let client = crate::services::http_client::outbound_client(
            crate::services::http_client::OutboundHttpProfile::LocalService,
        )
        .map_err(|error| async_graphql::Error::new(error.to_string()))?;

        match client.get(endpoint).send().await {
            Ok(response) if response.status().is_success() => {
                match response.json::<OllamaTagsResponse>().await {
                    Ok(tags) => Ok(OllamaConnectionResult {
                        success: true,
                        models: tags.models.into_iter().map(|model| model.name).collect(),
                        error: None,
                    }),
                    Err(error) => Ok(OllamaConnectionResult {
                        success: false,
                        models: Vec::new(),
                        error: Some(format!("Failed to parse Ollama model list: {error}")),
                    }),
                }
            }
            Ok(response) => Ok(OllamaConnectionResult {
                success: false,
                models: Vec::new(),
                error: Some(format!("Ollama returned HTTP {}", response.status())),
            }),
            Err(error) => Ok(OllamaConnectionResult {
                success: false,
                models: Vec::new(),
                error: Some(error.to_string()),
            }),
        }
    }

    #[graphql(name = "testLlmParser")]
    async fn test_llm_parser(
        &self,
        ctx: &Context<'_>,
        #[graphql(name = "input")] input: TestLlmParserInput,
    ) -> async_graphql::Result<LlmParserTestResult> {
        ctx.require_admin()?;
        let services = ctx.data_unchecked::<std::sync::Arc<crate::services::ServicesManager>>();
        let scan_service = services
            .get_library_scan()
            .await
            .ok_or_else(|| async_graphql::Error::new("Library scan service not available"))?;

        let regex_result =
            crate::services::library_scan::LibraryScanService::deterministic_parser_preview(
                &input.library_type,
                &input.filename,
            );

        match scan_service
            .test_ollama_parser(&input.library_type, &input.filename)
            .await
        {
            Ok(hint) => Ok(LlmParserTestResult {
                success: true,
                regex_result,
                llm_result: Some(LlmParsedHintResult::from_hint(hint, &input.library_type)),
                error: None,
            }),
            Err(error) => Ok(LlmParserTestResult {
                success: false,
                regex_result,
                llm_result: None,
                error: Some(error.to_string()),
            }),
        }
    }
}

/// What settling a library's duplicates did, in a sentence or two.
fn settlement_message(outcome: crate::services::library_scan::DuplicateSettlement) -> String {
    let mut parts = Vec::new();
    if outcome.settled > 0 {
        parts.push(format!(
            "Kept the better copy of {} duplicate(s).",
            outcome.settled
        ));
    }
    if outcome.closed > 0 {
        parts.push(format!(
            "Closed {} that were no longer duplicates.",
            outcome.closed
        ));
    }
    if outcome.left > 0 {
        parts.push(format!(
            "{} need you to choose: both copies are played by titles.",
            outcome.left
        ));
    }
    if parts.is_empty() {
        "No duplicates to settle.".to_string()
    } else {
        parts.join(" ")
    }
}
