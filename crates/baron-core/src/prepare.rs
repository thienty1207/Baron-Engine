use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::authority::classify_request;
use crate::autopilot::pending_approval_warning;
use crate::capability::runtime_backend_report_for_operation;
use crate::config::{
    find_project_root, load_project_config, resolve_vault_path_for_repo, ProjectPlatform,
};
use crate::context::compile_context_for_lifecycle_identity;
use crate::control_plane::{
    gate_evidence_status_strict_for_operation, route_task_for_operation, validate_control_plane,
};
use crate::execution_receipt::ReceiptContext;
use crate::intent::operation_intent_for_identity;
use crate::operation::{
    canonical_task_text, task_id_for_task, LifecycleIdentity, OperationContext,
    OperationIdentityError, SupportedAdapter,
};
use crate::plan::indexed_plan_status_for_identity;
use crate::platform::{platform_name, render_platform_context};
use crate::proof::proof_for_operation;
use crate::risk::RiskLane;
use crate::security_audit::{
    SecurityAuditLanguageCoverage, SecurityAuditScopeExclusion, SecurityAuditStackSignal,
    SecurityAuditUnsupportedEvidence, SHARED_ATTACK_CLASSES,
};
use crate::security_audit_remediation::MAX_SECURITY_AUDIT_REMEDIATION_CYCLES;
use crate::security_audit_safety::{assess_audit_sandbox, AuditSandboxReadinessV1};
use crate::security_audit_workflow::{
    AuditMode, AuditPhase, SECURITY_AUDIT_LIFECYCLE_SURFACES,
    SECURITY_AUDIT_WORKFLOW_SCHEMA_VERSION,
};
use crate::task_state::{canonical_plan_next, operation_scoped_source};
use crate::trace::{latest_trace_score_for_operation_in_vault, TraceOperationBinding};
use crate::vault::ensure_vault;
use crate::work_shape::{decide_work_shape, DurabilityNeed, JudgmentNeed, LifecycleDepth};

pub const PREPARE_SCHEMA_VERSION: u32 = 1;
pub const PREPARE_MAX_INPUT_BYTES: usize = 128 * 1024;
pub const PREPARE_MAX_TASK_CHARS: usize = 96 * 1024;
pub const PREPARE_MAX_OUTPUT_CONTEXT_CHARS: usize = 8_000;
const MAX_IDENTIFIER_CHARS: usize = 256;
const MAX_STATUS_CHARS: usize = 3_600;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PrepareRequestV1 {
    pub schema_version: u32,
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepareErrorCode {
    InvalidInput,
    UnsupportedAdapter,
    ProjectState,
    Internal,
}

impl PrepareErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::UnsupportedAdapter => "unsupported_adapter",
            Self::ProjectState => "project_state",
            Self::Internal => "internal",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            Self::InvalidInput => 2,
            Self::UnsupportedAdapter => 3,
            Self::ProjectState => 4,
            Self::Internal => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareError {
    pub code: PrepareErrorCode,
    pub message: String,
    pub details: BTreeMap<String, String>,
}

impl PrepareError {
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(PrepareErrorCode::InvalidInput, message)
    }

    pub fn unsupported_adapter(message: impl Into<String>) -> Self {
        Self::new(PrepareErrorCode::UnsupportedAdapter, message)
    }

    pub fn project_state(message: impl Into<String>) -> Self {
        Self::new(PrepareErrorCode::ProjectState, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(PrepareErrorCode::Internal, message)
    }

    pub fn with_detail(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.details.insert(key.into(), value.into());
        self
    }

    pub fn exit_code(&self) -> i32 {
        self.code.exit_code()
    }

    pub fn envelope(&self) -> PrepareErrorEnvelope {
        PrepareErrorEnvelope {
            schema_version: PREPARE_SCHEMA_VERSION,
            ok: false,
            error: PrepareErrorBody {
                error_code: self.code.as_str().to_string(),
                message: self.message.clone(),
                details: self.details.clone(),
            },
        }
    }

    fn new(code: PrepareErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: BTreeMap::new(),
        }
    }
}

impl fmt::Display for PrepareError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for PrepareError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrepareErrorEnvelope {
    pub schema_version: u32,
    pub ok: bool,
    pub error: PrepareErrorBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrepareErrorBody {
    pub error_code: String,
    pub message: String,
    pub details: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparePacketV1 {
    pub schema_version: u32,
    pub ok: bool,
    pub project_id: String,
    pub adapter: String,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub task: PrepareTask,
    pub authority: PrepareAuthority,
    pub intent: PrepareIntent,
    pub work_shape: PrepareWorkShape,
    pub risk: RiskLane,
    pub profile: PrepareProfile,
    pub route: PrepareRoute,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_audit: Option<PrepareSecurityAuditPlan>,
    pub context: PrepareContext,
    pub continuity: PrepareContinuity,
    pub verification: PrepareVerification,
    pub blockers: Vec<PrepareIssue>,
    pub warnings: Vec<PrepareIssue>,
    pub unknowns: Vec<String>,
    pub next_action: PrepareNextAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareTask {
    pub id: String,
    pub summary: String,
    pub text: String,
    pub resumed: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareAuthority {
    pub classification: String,
    pub mutation_allowed: bool,
    pub reason: String,
    pub next_action: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareIntent {
    pub available: bool,
    pub id: Option<String>,
    pub title: Option<String>,
    pub confirmed: bool,
    pub current_behavior: Option<String>,
    pub target_behavior: Option<String>,
    pub scope: Option<String>,
    pub non_goals: Vec<String>,
    pub constraints: Vec<String>,
    pub decisions: Vec<String>,
    pub required_proof: Option<String>,
    pub unknowns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareWorkShape {
    pub durability: String,
    pub judgment: String,
    pub lifecycle: String,
    pub proof_required: bool,
    pub work_shape: String,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareProfile {
    pub platform: String,
    pub extensions: Vec<String>,
    pub context: String,
    pub unknown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareRoute {
    pub explanation: String,
    pub selected_skills: Vec<PrepareRouteItem>,
    pub mandatory_agents: Vec<PrepareAgent>,
    pub optional_agents: Vec<PrepareRouteItem>,
    pub skipped: Vec<String>,
}

/// A routing plan, not evidence that an audit was executed or passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareSecurityAuditPlan {
    pub audit_mode: String,
    #[serde(default)]
    pub workflow_schema_version: u32,
    #[serde(default)]
    pub required_phases: Vec<String>,
    #[serde(default)]
    pub minimum_candidate_verifiers: usize,
    #[serde(default)]
    pub validator_command: String,
    #[serde(default)]
    pub remediation_policy: PrepareSecurityAuditRemediationPolicy,
    #[serde(default)]
    pub sandbox_readiness: AuditSandboxReadinessV1,
    #[serde(default)]
    pub planned_lifecycle_surfaces: Vec<String>,
    pub scope: Vec<String>,
    #[serde(default)]
    pub scope_truncated: bool,
    pub detected_languages: Vec<String>,
    #[serde(default)]
    pub language_coverage: Vec<SecurityAuditLanguageCoverage>,
    #[serde(default)]
    pub stack_signals: Vec<SecurityAuditStackSignal>,
    #[serde(default)]
    pub scope_exclusions: Vec<SecurityAuditScopeExclusion>,
    #[serde(default)]
    pub unsupported_evidence: Vec<SecurityAuditUnsupportedEvidence>,
    #[serde(default)]
    pub planned_attack_classes: Vec<String>,
    #[serde(default)]
    pub coverage_gaps: Vec<String>,
    #[serde(default)]
    pub checks_run: Vec<PrepareSecurityAuditCheck>,
    #[serde(default)]
    pub coverage_inventory_truncated: bool,
    pub required_validation: Vec<String>,
    pub capability_blockers: Vec<String>,
    pub execution_status: String,
}

/// A bounded workflow projection. It describes source-edit authority separately
/// from permission to execute target-controlled code or close remediation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareSecurityAuditRemediationPolicy {
    pub validator_command: String,
    pub max_cycles: usize,
    pub required_steps: Vec<String>,
    pub blocker: String,
    pub execution_status: String,
    /// Allows a narrow source edit after a finding is independently confirmed.
    /// This never authorizes target execution, a passing regression, or closure.
    pub auto_fix_authorized: bool,
    pub closure_authorized: bool,
}

impl Default for PrepareSecurityAuditRemediationPolicy {
    fn default() -> Self {
        Self {
            validator_command: "baron security-audit validate-remediation".to_string(),
            max_cycles: MAX_SECURITY_AUDIT_REMEDIATION_CYCLES,
            required_steps: vec![
                "independently_confirm_the_in_scope_finding".to_string(),
                "inspect_affected_source_and_connected_data_flow".to_string(),
                "write_a_failing_regression_check_when_feasible".to_string(),
                "apply_a_narrow_fix_through_superpowers_tdd".to_string(),
                "pass_regression_checks_in_an_enforced_sandbox".to_string(),
                "targeted_re_audit_the_exact_post_fix_source".to_string(),
                "record_independent_security_auditor_gate".to_string(),
                "record_current_operation_proof_and_trace".to_string(),
            ],
            blocker: "sandbox_backend_unverified".to_string(),
            execution_status: "not_run".to_string(),
            auto_fix_authorized: false,
            closure_authorized: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareSecurityAuditCheck {
    pub check_id: String,
    pub status: String,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareRouteItem {
    pub name: String,
    pub reason: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareAgent {
    pub name: String,
    pub required: bool,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareContext {
    pub target: String,
    pub text: String,
    pub truncated: bool,
    pub max_chars: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareContinuity {
    pub available: bool,
    pub resumed: bool,
    pub plan_status: Option<String>,
    pub plan_next_action: Option<String>,
    pub recovery_outcome: Option<String>,
    pub safe_next_action: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareVerification {
    pub proof_required: bool,
    pub required_trace_tier: String,
    pub mandatory_gates: Vec<String>,
    pub gate_evidence_passed: bool,
    pub missing_gate_evidence: Vec<String>,
    pub latest_proof: Option<PrepareProof>,
    pub trace: Option<PrepareTrace>,
    pub runtime_passed: bool,
    pub runtime_blockers: Vec<String>,
    pub runtime_warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareProof {
    pub id: String,
    pub summary: String,
    pub capability_gate_passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareTrace {
    pub achieved: String,
    pub required: String,
    pub passed: bool,
    pub missing_fields: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareIssue {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareNextAction {
    pub action: String,
    pub requires_confirmation: bool,
}

pub fn decode_request(bytes: &[u8]) -> Result<PrepareRequestV1, PrepareError> {
    if bytes.len() > PREPARE_MAX_INPUT_BYTES {
        return Err(PrepareError::invalid_input(format!(
            "prepare input exceeds the {} byte limit",
            PREPARE_MAX_INPUT_BYTES
        ))
        .with_detail("max_bytes", PREPARE_MAX_INPUT_BYTES.to_string()));
    }
    let mut request: PrepareRequestV1 = serde_json::from_slice(bytes).map_err(|error| {
        PrepareError::invalid_input("prepare input is not valid JSON")
            .with_detail("parser", error.to_string())
    })?;
    validate_request(&mut request)?;
    Ok(request)
}

pub fn prepare(
    request: PrepareRequestV1,
    adapter_input: &str,
    repo_start: impl AsRef<Path>,
    vault_override: Option<PathBuf>,
) -> Result<PreparePacketV1, PrepareError> {
    let mut request = request;
    validate_request(&mut request)?;
    let adapter = SupportedAdapter::parse(adapter_input)
        .map_err(|error| PrepareError::unsupported_adapter(error.to_string()))?;
    let repo_root = find_project_root(repo_start).map_err(project_error)?;
    let config = load_project_config(&repo_root).map_err(project_error)?;
    if config.project_id.trim().is_empty() {
        return Err(PrepareError::project_state(
            "Baron project state does not contain a project identity",
        ));
    }
    let identity = LifecycleIdentity::resolve(
        &config.project_id,
        &request.task,
        adapter,
        request.session_id.as_deref(),
        request.request_id.as_deref(),
    )
    .map_err(prepare_identity_error)?;
    request.session_id = Some(identity.session_id().to_string());
    request.request_id = Some(identity.request_id().to_string());
    let task_id = identity.task_id().to_string();
    let operation_id = identity.operation_id().to_string();
    let operation = OperationContext::from_identity(&identity);
    let vault_path =
        resolve_vault_path_for_repo(vault_override, &repo_root).map_err(project_error)?;
    let vault = ensure_vault(&vault_path, &repo_root).map_err(project_error)?;

    let authority = classify_request(&request.task);
    let work_shape = decide_work_shape(&repo_root, &request.task).map_err(internal_error)?;
    let control_plane = validate_control_plane(&repo_root).map_err(project_error)?;
    let route = route_task_for_operation(&repo_root, &request.task, work_shape.risk, &operation)
        .map_err(project_error)?;

    let intent_source = operation_intent_for_identity(&repo_root, &identity, MAX_STATUS_CHARS)
        .map_err(project_error)?
        .unwrap_or_default();
    let plan_source =
        indexed_plan_status_for_identity(&repo_root, &identity).map_err(project_error)?;
    let continuity_source = operation_scoped_source(
        &crate::continuity::operation_checkpoint_path(&repo_root, &identity),
        &identity,
        MAX_STATUS_CHARS,
    );
    let recovery_source = operation_scoped_source(
        &crate::continuity::operation_recovery_path(&repo_root, &identity),
        &identity,
        MAX_STATUS_CHARS,
    );
    let intent = project_intent(&intent_source);
    let continuity = project_continuity(&plan_source, &continuity_source, &recovery_source);
    let profile_context = render_platform_context(&repo_root, Some(&request.task));
    let profile = project_profile(&config, profile_context);
    let context_text = compile_context_for_lifecycle_identity(
        &repo_root,
        &vault_path,
        &identity,
        Some(&request.task),
    )
    .map_err(project_error)?;
    let (context_text, context_truncated) =
        bounded(&context_text, PREPARE_MAX_OUTPUT_CONTEXT_CHARS);

    let gate_status = gate_evidence_status_strict_for_operation(
        &repo_root,
        &route.mandatory_agents,
        &task_id,
        &operation_id,
        adapter.as_str(),
        Some(identity.session_id()),
        Some(identity.request_id()),
    )
    .map_err(project_error)?;
    let proof_binding = ReceiptContext::for_identity(&identity, "proof").map_err(project_error)?;
    let proof = proof_for_operation(&repo_root, &proof_binding).map_err(project_error)?;
    let trace = proof
        .as_ref()
        .map(|proof| {
            let binding = TraceOperationBinding::from_operation(&operation, &proof.id)
                .map_err(project_error)?;
            latest_trace_score_for_operation_in_vault(&repo_root, &vault, &binding)
                .map_err(project_error)
        })
        .transpose()?
        .flatten();
    let runtime =
        runtime_backend_report_for_operation(&repo_root, &operation).map_err(project_error)?;

    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    let mut unknowns = Vec::new();
    if !control_plane.passed {
        blockers.push(PrepareIssue {
            code: "control_plane_invalid".to_string(),
            message: control_plane.diagnostics.join("; "),
        });
    }
    if matches!(work_shape.judgment, JudgmentNeed::UserConfirmation) && !intent.confirmed {
        blockers.push(PrepareIssue {
            code: "intent_confirmation_required".to_string(),
            message: "The current work shape requires confirmed intent before mutation."
                .to_string(),
        });
    }
    if continuity.available && !continuity.resumed && continuity.safe_next_action.is_none() {
        blockers.push(PrepareIssue {
            code: "continuity_unresolved".to_string(),
            message: "Continuity state exists but does not expose a safe next action.".to_string(),
        });
    }
    if !runtime.blocking_gaps.is_empty() {
        blockers.push(PrepareIssue {
            code: "runtime_requirements_unmet".to_string(),
            message: runtime.blocking_gaps.join("; "),
        });
    }
    if !gate_status.passed && work_shape.proof_required {
        warnings.push(PrepareIssue {
            code: "gate_evidence_missing".to_string(),
            message: format!(
                "Required gate evidence is not yet recorded for: {}",
                gate_status.missing_agents.join(", ")
            ),
        });
    }
    if !intent.available {
        unknowns.push("no current intent brief is recorded".to_string());
    } else if !intent.confirmed {
        warnings.push(PrepareIssue {
            code: "intent_unconfirmed".to_string(),
            message: "The current intent brief is present but not confirmed.".to_string(),
        });
    }
    if profile.unknown {
        unknowns.push("no configured platform profile is available".to_string());
    }
    if runtime.warnings.is_empty() {
        // Keep the packet shape stable without manufacturing a warning.
    } else {
        warnings.extend(runtime.warnings.iter().take(8).map(|warning| PrepareIssue {
            code: "runtime_warning".to_string(),
            message: warning.clone(),
        }));
    }
    unknowns.push("operation-bound Product Harness story is unknown".to_string());
    if let Some(message) = pending_approval_warning(&repo_root, &vault) {
        warnings.push(PrepareIssue {
            code: "autopilot_approval_pending".to_string(),
            message,
        });
    }

    let task_text = bounded(&request.task, PREPARE_MAX_OUTPUT_CONTEXT_CHARS);
    let remediation_edit_authorized = authority.mutation_allowed && blockers.is_empty();
    let security_audit = prepare_security_audit_plan(
        &repo_root,
        &request.task,
        work_shape.risk,
        &route,
        &operation,
        remediation_edit_authorized,
    );
    let selected_skills = route
        .selected_skills
        .iter()
        .map(|item| PrepareRouteItem {
            name: item.name.clone(),
            reason: item.reason.clone(),
            path: format!(".baron/core/skills/{}", item.name),
        })
        .collect::<Vec<_>>();
    let mandatory_agents = route
        .mandatory_agents
        .iter()
        .map(|name| PrepareAgent {
            name: name.clone(),
            required: true,
            path: format!(".baron/core/agents/{name}.toml"),
        })
        .collect::<Vec<_>>();
    let optional_agents = route
        .optional_agents
        .iter()
        .map(|item| PrepareRouteItem {
            name: item.name.clone(),
            reason: item.reason.clone(),
            path: format!(".baron/core/agents/{}.toml", item.name),
        })
        .collect::<Vec<_>>();

    Ok(PreparePacketV1 {
        schema_version: PREPARE_SCHEMA_VERSION,
        ok: true,
        project_id: identity.project_id().to_string(),
        adapter: adapter.as_str().to_string(),
        session_id: Some(identity.session_id().to_string()),
        request_id: Some(identity.request_id().to_string()),
        operation_id: Some(operation_id),
        task: PrepareTask {
            id: task_id,
            summary: task_summary(&request.task),
            text: task_text.0,
            resumed: continuity.resumed,
            truncated: task_text.1,
        },
        authority: PrepareAuthority {
            classification: authority.authority.as_str().to_string(),
            mutation_allowed: authority.mutation_allowed,
            reason: authority.reason,
            next_action: authority.next_action,
        },
        intent,
        work_shape: project_work_shape(&work_shape),
        risk: work_shape.risk,
        profile,
        route: PrepareRoute {
            explanation: route.explanation,
            selected_skills,
            mandatory_agents,
            optional_agents,
            skipped: route.skipped,
        },
        security_audit,
        context: PrepareContext {
            target: adapter.as_str().to_string(),
            text: context_text,
            truncated: context_truncated,
            max_chars: PREPARE_MAX_OUTPUT_CONTEXT_CHARS,
        },
        continuity,
        verification: PrepareVerification {
            proof_required: work_shape.proof_required,
            required_trace_tier: work_shape.risk.required_trace_tier().to_string(),
            mandatory_gates: route.mandatory_agents,
            gate_evidence_passed: gate_status.passed,
            missing_gate_evidence: gate_status.missing_agents,
            latest_proof: proof.map(|record| PrepareProof {
                id: record.id,
                summary: bounded(&record.summary, 1_000).0,
                capability_gate_passed: record.capability_gate_passed,
            }),
            trace: trace.map(|score| PrepareTrace {
                achieved: score.achieved.as_str().to_string(),
                required: score.required.as_str().to_string(),
                passed: score.passed,
                missing_fields: score.missing_fields.into_iter().take(16).collect(),
                warnings: score.warnings.into_iter().take(16).collect(),
            }),
            runtime_passed: runtime.passed,
            runtime_blockers: runtime.blocking_gaps.into_iter().take(16).collect(),
            runtime_warnings: runtime.warnings.into_iter().take(16).collect(),
        },
        blockers,
        warnings,
        unknowns,
        next_action: PrepareNextAction {
            action: work_shape.next_action,
            requires_confirmation: matches!(work_shape.judgment, JudgmentNeed::UserConfirmation),
        },
    })
}

fn prepare_security_audit_plan(
    repo_root: &Path,
    task: &str,
    risk: RiskLane,
    route: &crate::control_plane::RouteReport,
    operation: &OperationContext,
    remediation_edit_authorized: bool,
) -> Option<PrepareSecurityAuditPlan> {
    if !route
        .selected_skills
        .iter()
        .any(|skill| skill.name == "security-audit")
    {
        return None;
    }

    let mut scope = Vec::new();
    let mut scope_truncated = route.affected_paths_truncated;
    let task_paths = task.split(|character: char| {
        character.is_whitespace() || matches!(character, '`' | '"' | '\'')
    });
    for token in task_paths.chain(route.affected_paths.iter().map(String::as_str)) {
        let token = token.trim_matches(|character: char| {
            matches!(
                character,
                '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
            )
        });
        if !is_safe_security_audit_scope_path(token) {
            continue;
        }
        if scope.iter().any(|known| known == token) {
            continue;
        }
        if scope.len() >= 32 {
            scope_truncated = true;
            continue;
        }
        scope.push(token.to_string());
    }

    if scope.is_empty() {
        scope.push("planned_application_or_security_boundary".to_string());
    }
    let audit_mode = match (risk, route.security_sensitive) {
        (RiskLane::High, _) => AuditMode::Deep,
        (_, true) => AuditMode::Standard,
        _ => AuditMode::Focused,
    };
    let mut discovery = crate::security_audit::discover_security_audit_coverage(repo_root, &scope);
    for language in &mut discovery.languages {
        if language.in_scope {
            language.lifecycle_surfaces = SECURITY_AUDIT_LIFECYCLE_SURFACES
                .iter()
                .map(|surface| surface.to_string())
                .collect();
        }
    }
    let in_scope_languages = discovery
        .languages
        .iter()
        .filter(|language| language.in_scope)
        .collect::<Vec<_>>();
    let detected_languages = discovery
        .languages
        .iter()
        .map(|language| language.language.clone())
        .collect::<Vec<_>>();
    let mut coverage_gaps = discovery
        .coverage_gaps
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    for language in &discovery.languages {
        coverage_gaps.extend(
            language
                .coverage_gaps
                .iter()
                .filter(|gap| gap.as_str() != "language_detected_outside_requested_scope")
                .cloned(),
        );
    }
    let sandbox_readiness = assess_audit_sandbox(repo_root, operation)
        .unwrap_or_else(|_| AuditSandboxReadinessV1::unverified());
    let mut capability_blockers = sandbox_readiness.blockers.clone();
    if in_scope_languages.is_empty() {
        capability_blockers.push("language_coverage_unknown".to_string());
    }
    if !discovery.unsupported_evidence.is_empty() {
        capability_blockers.push("unsupported_language_evidence".to_string());
    }
    if scope_truncated {
        capability_blockers.push("audit_scope_truncated".to_string());
    }
    if discovery.scan_truncated {
        capability_blockers.push("language_coverage_inventory_truncated".to_string());
    }
    if !coverage_gaps.is_empty()
        && !capability_blockers.contains(&"language_coverage_inventory_truncated".to_string())
    {
        capability_blockers.push("language_coverage_incomplete".to_string());
    }

    let planned_attack_classes = SHARED_ATTACK_CLASSES
        .iter()
        .filter(|attack_class| {
            in_scope_languages.iter().any(|language| {
                language
                    .planned_attack_classes
                    .iter()
                    .any(|planned| planned.as_str() == **attack_class)
            })
        })
        .map(|attack_class| attack_class.to_string())
        .collect();
    let remediation_policy = PrepareSecurityAuditRemediationPolicy {
        auto_fix_authorized: remediation_edit_authorized,
        ..PrepareSecurityAuditRemediationPolicy::default()
    };
    Some(PrepareSecurityAuditPlan {
        audit_mode: audit_mode.as_str().to_string(),
        workflow_schema_version: SECURITY_AUDIT_WORKFLOW_SCHEMA_VERSION,
        required_phases: AuditPhase::ordered()
            .iter()
            .map(|phase| phase.as_str().to_string())
            .collect(),
        minimum_candidate_verifiers: audit_mode.minimum_candidate_verifiers(),
        validator_command: "baron security-audit validate-run".to_string(),
        remediation_policy,
        sandbox_readiness,
        planned_lifecycle_surfaces: SECURITY_AUDIT_LIFECYCLE_SURFACES
            .iter()
            .map(|surface| surface.to_string())
            .collect(),
        scope,
        scope_truncated,
        detected_languages,
        language_coverage: discovery.languages,
        stack_signals: discovery.stack_signals,
        scope_exclusions: discovery.scope_exclusions,
        unsupported_evidence: discovery.unsupported_evidence,
        planned_attack_classes,
        coverage_gaps: coverage_gaps.into_iter().collect(),
        checks_run: Vec::new(),
        coverage_inventory_truncated: discovery.scan_truncated,
        required_validation: vec![
            "complete_reconnaissance_before_coverage_led_hunting".to_string(),
            "complete_coverage_led_hunting_before_candidate_validation".to_string(),
            "expand_scope_when_candidate_crosses_connected_boundary".to_string(),
            "validate_each_candidate_with_a_fresh_independent_reviewer".to_string(),
            "validate_versioned_findings_and_coverage_ledger".to_string(),
            "independently_re_read_confirmed_records".to_string(),
            "derive_target_neutral_report_with_residual_coverage".to_string(),
        ],
        capability_blockers,
        execution_status: "not_run".to_string(),
    })
}

fn is_safe_security_audit_scope_path(token: &str) -> bool {
    if token.is_empty()
        || token.chars().count() > 256
        || token.contains(':')
        || token.starts_with('\\')
    {
        return false;
    }
    let path = Path::new(token);
    !path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        && (token.contains('/')
            || token.contains('\\')
            || path.extension().is_some()
            || path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    matches!(
                        name.to_ascii_lowercase().as_str(),
                        "dockerfile" | "makefile" | "justfile" | "jenkinsfile"
                    )
                }))
}

fn validate_request(request: &mut PrepareRequestV1) -> Result<(), PrepareError> {
    if request.schema_version != PREPARE_SCHEMA_VERSION {
        return Err(PrepareError::invalid_input(format!(
            "unsupported prepare schema version {}; expected {}",
            request.schema_version, PREPARE_SCHEMA_VERSION
        ))
        .with_detail(
            "expected_schema_version",
            PREPARE_SCHEMA_VERSION.to_string(),
        ));
    }
    request.task = canonical_task_text(&request.task)
        .map_err(|error| PrepareError::invalid_input(error.to_string()))?;
    if request.task.chars().count() > PREPARE_MAX_TASK_CHARS {
        return Err(PrepareError::invalid_input(format!(
            "task exceeds the {} character limit",
            PREPARE_MAX_TASK_CHARS
        ))
        .with_detail("max_task_chars", PREPARE_MAX_TASK_CHARS.to_string()));
    }
    normalize_identifier("session_id", &mut request.session_id)?;
    normalize_identifier("request_id", &mut request.request_id)?;
    Ok(())
}

fn normalize_identifier(name: &str, value: &mut Option<String>) -> Result<(), PrepareError> {
    let Some(current) = value.as_ref() else {
        return Ok(());
    };
    let trimmed = current.trim().to_string();
    if trimmed.is_empty() {
        *value = None;
    } else if trimmed.chars().count() > MAX_IDENTIFIER_CHARS {
        return Err(PrepareError::invalid_input(format!(
            "{name} exceeds the {MAX_IDENTIFIER_CHARS} character limit"
        )));
    } else if trimmed.chars().any(char::is_control) {
        return Err(PrepareError::invalid_input(format!(
            "{name} must not contain control characters"
        )));
    } else {
        *value = Some(trimmed);
    }
    Ok(())
}

fn project_error(error: impl fmt::Display) -> PrepareError {
    PrepareError::project_state(error.to_string())
}

fn internal_error(error: impl fmt::Display) -> PrepareError {
    PrepareError::internal(error.to_string())
}

fn prepare_identity_error(error: OperationIdentityError) -> PrepareError {
    match error {
        OperationIdentityError::RandomIdentifier(_) => PrepareError::internal(error.to_string()),
        OperationIdentityError::InvalidField { ref field, .. } if field == "project_id" => {
            PrepareError::project_state(error.to_string())
        }
        _ => PrepareError::invalid_input(error.to_string()),
    }
}

/// Computes the stable task identity used by both the control-plane prepare
/// command and native hook preparation. Keeping this helper public prevents
/// the hook bridge from inventing a second task identity algorithm.
pub fn task_id_for_request(project_id: &str, request: &PrepareRequestV1) -> String {
    task_id_for_task(project_id, &request.task)
        .expect("task_id_for_request requires a validated project and task")
}

/// Computes the stable operation identity shared by Prepare and native hook
/// bridges. It is deliberately distinct from task identity so receipts from a
/// different operation cannot satisfy the current request's gates.
pub fn operation_id_for_request(
    project_id: &str,
    adapter: SupportedAdapter,
    request: &PrepareRequestV1,
) -> Result<String, OperationIdentityError> {
    let session_id = request
        .session_id
        .as_deref()
        .ok_or_else(|| invalid_request_identity("session_id"))?;
    let request_id = request
        .request_id
        .as_deref()
        .ok_or_else(|| invalid_request_identity("request_id"))?;
    if session_id.trim().is_empty() {
        return Err(invalid_request_identity("session_id"));
    }
    if request_id.trim().is_empty() {
        return Err(invalid_request_identity("request_id"));
    }
    let identity = LifecycleIdentity::resolve(
        project_id,
        &request.task,
        adapter,
        Some(session_id),
        Some(request_id),
    )?;
    Ok(identity.operation_id().to_string())
}

fn invalid_request_identity(field: &str) -> OperationIdentityError {
    OperationIdentityError::InvalidField {
        field: field.to_string(),
        reason: "is required for operation identity derivation".to_string(),
    }
}

fn task_summary(task: &str) -> String {
    let first_line = task.lines().next().unwrap_or(task).trim();
    bounded(first_line, 240).0
}

fn bounded(value: &str, limit: usize) -> (String, bool) {
    let output = value.chars().take(limit).collect::<String>();
    (output, value.chars().count() > limit)
}

fn project_work_shape(decision: &crate::work_shape::WorkShapeDecision) -> PrepareWorkShape {
    PrepareWorkShape {
        durability: durability_name(decision.durability).to_string(),
        judgment: judgment_name(decision.judgment).to_string(),
        lifecycle: lifecycle_name(decision.lifecycle).to_string(),
        proof_required: decision.proof_required,
        work_shape: decision.work_shape.as_str().to_string(),
        reasons: decision.reasons.clone(),
    }
}

fn durability_name(value: DurabilityNeed) -> &'static str {
    match value {
        DurabilityNeed::None => "none",
        DurabilityNeed::Ephemeral => "ephemeral",
        DurabilityNeed::Durable => "durable",
    }
}

fn judgment_name(value: JudgmentNeed) -> &'static str {
    match value {
        JudgmentNeed::None => "none",
        JudgmentNeed::UserConfirmation => "user_confirmation",
    }
}

fn lifecycle_name(value: LifecycleDepth) -> &'static str {
    match value {
        LifecycleDepth::ReadOnly => "read_only",
        LifecycleDepth::Focused => "focused",
        LifecycleDepth::Full => "full",
    }
}

fn project_profile(config: &crate::config::ProjectConfig, context: String) -> PrepareProfile {
    let platform = config.platform.map(platform_name).unwrap_or("unknown");
    PrepareProfile {
        platform: platform.to_string(),
        extensions: config
            .platform_extensions
            .iter()
            .map(|platform| platform_name(*platform).to_string())
            .collect(),
        context: bounded(&context, 3_200).0,
        unknown: config.platform.is_none()
            || matches!(config.platform, Some(ProjectPlatform::Unknown)),
    }
}

fn project_intent(source: &str) -> PrepareIntent {
    let available = source.contains("# Baron Intent Brief");
    PrepareIntent {
        available,
        id: bullet_value(source, "- ID: "),
        title: bullet_value(source, "- Title: "),
        confirmed: bullet_value(source, "- Confirmation: ")
            .map(|value| value == "confirmed")
            .unwrap_or(false),
        current_behavior: section_value(source, "## Current Behavior"),
        target_behavior: section_value(source, "## Target Behavior"),
        scope: section_value(source, "## Scope"),
        non_goals: section_list(source, "## Non-Goals"),
        constraints: section_list(source, "## Constraints"),
        decisions: section_list(source, "## Decisions"),
        required_proof: section_value(source, "## Required Proof"),
        unknowns: section_list(source, "## Remaining Unknowns"),
    }
}

fn project_continuity(
    plan_source: &str,
    continuity_source: &str,
    recovery_source: &str,
) -> PrepareContinuity {
    let plan_status = bullet_value(plan_source, "- Status: ");
    let plan_next_action = canonical_plan_next(plan_source);
    let recovery_outcome = bullet_value(recovery_source, "- Outcome: ");
    let safe_next_action = section_value(recovery_source, "## Safe Next Action")
        .or_else(|| {
            bullet_value(continuity_source, "- Next action: ")
                .filter(|action| !action.starts_with("unknown"))
        })
        .or_else(|| plan_next_action.clone());
    let plan_interrupted = matches!(plan_status.as_deref(), Some("interrupted" | "in_progress"));
    let recovery_interrupted = matches!(
        recovery_outcome.as_deref(),
        Some("failed" | "blocked" | "interrupted")
    );
    let current_task_resume =
        continuity_source.contains("- Current task: ") && safe_next_action.is_some();
    let resumed = (plan_interrupted || recovery_interrupted || current_task_resume)
        && safe_next_action.is_some();
    let available = plan_status.is_some()
        || recovery_outcome.is_some()
        || continuity_source.contains("- Current task: ");
    PrepareContinuity {
        available,
        resumed,
        plan_status,
        plan_next_action,
        recovery_outcome,
        safe_next_action,
        summary: bounded(
            &format!("{plan_source}\n{continuity_source}\n{recovery_source}"),
            MAX_STATUS_CHARS,
        )
        .0,
    }
}

fn bullet_value(source: &str, prefix: &str) -> Option<String> {
    source.lines().find_map(|line| {
        line.strip_prefix(prefix)
            .map(|value| value.trim().trim_matches('`').trim().to_string())
    })
}

fn section_value(source: &str, heading: &str) -> Option<String> {
    let mut values = Vec::new();
    let mut active = false;
    for line in source.lines() {
        if line.trim() == heading {
            active = true;
            continue;
        }
        if active && line.starts_with("## ") {
            break;
        }
        if active && !line.trim().is_empty() {
            values.push(line.trim().trim_start_matches("- ").to_string());
        }
    }
    if values.is_empty() {
        None
    } else {
        Some(bounded(&values.join("\n"), 1_600).0)
    }
}

fn section_list(source: &str, heading: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut active = false;
    for line in source.lines() {
        if line.trim() == heading {
            active = true;
            continue;
        }
        if active && line.starts_with("## ") {
            break;
        }
        if active {
            if let Some(value) = line.trim().strip_prefix("- ") {
                values.push(bounded(value.trim(), 600).0);
            }
        }
    }
    values.into_iter().take(16).collect()
}

#[cfg(test)]
mod security_audit_plan_tests {
    use super::*;
    use crate::control_plane::{RouteReport, RoutingDecision};
    use std::fs;
    use tempfile::tempdir;

    fn selected_route(security_sensitive: bool, affected_paths: Vec<String>) -> RouteReport {
        RouteReport {
            selected_skills: vec![RoutingDecision {
                name: "security-audit".to_string(),
                reason: "test route".to_string(),
            }],
            mandatory_agents: Vec::new(),
            optional_agents: Vec::new(),
            skipped: Vec::new(),
            explanation: String::new(),
            verification: Vec::new(),
            profile: None,
            security_sensitive,
            affected_paths,
            affected_paths_truncated: false,
        }
    }

    fn security_audit_operation() -> OperationContext {
        OperationContext::new(SupportedAdapter::Codex)
            .with_session_id("prepare-test-session")
            .with_request_id("prepare-test-request")
            .with_task_id("prepare-test-task")
            .with_operation_id("prepare-test-operation")
    }

    #[test]
    fn plan_includes_operation_paths_and_requires_boundary_expansion() {
        let temp = tempdir().unwrap();
        let route = selected_route(true, vec!["src/AuthController.java".to_string()]);

        let plan = prepare_security_audit_plan(
            temp.path(),
            "fix this",
            RiskLane::Medium,
            &route,
            &security_audit_operation(),
            false,
        )
        .unwrap();

        assert_eq!(plan.audit_mode, "standard");
        assert_eq!(plan.scope, ["src/AuthController.java"]);
        assert_eq!(plan.detected_languages, ["java"]);
        assert!(plan
            .required_validation
            .contains(&"complete_reconnaissance_before_coverage_led_hunting".to_string()));
        assert!(plan
            .required_validation
            .contains(&"expand_scope_when_candidate_crosses_connected_boundary".to_string()));
    }

    #[test]
    fn plan_separates_authorized_source_fix_from_sandboxed_execution_and_closure() {
        let temp = tempdir().unwrap();
        let route = selected_route(true, vec!["src/AuthController.java".to_string()]);

        let plan = prepare_security_audit_plan(
            temp.path(),
            "implement request validation",
            RiskLane::Medium,
            &route,
            &security_audit_operation(),
            true,
        )
        .unwrap();

        assert!(plan.remediation_policy.auto_fix_authorized);
        assert!(!plan.remediation_policy.closure_authorized);
        assert_eq!(plan.remediation_policy.execution_status, "not_run");
        assert_eq!(
            plan.remediation_policy.blocker,
            "sandbox_backend_unverified"
        );
        assert!(!plan.sandbox_readiness.execution_allowed);
    }

    #[test]
    fn plan_keeps_build_manifest_scope_and_language_evidence() {
        let temp = tempdir().unwrap();
        let route = selected_route(false, Vec::new());

        let plan = prepare_security_audit_plan(
            temp.path(),
            "change build.gradle",
            RiskLane::Medium,
            &route,
            &security_audit_operation(),
            false,
        )
        .unwrap();

        assert_eq!(plan.scope, ["build.gradle"]);
        assert_eq!(plan.detected_languages, ["java"]);
    }

    #[test]
    fn generic_high_risk_work_uses_focused_mode_and_unsafe_paths_stay_unknown() {
        let temp = tempdir().unwrap();
        let route = selected_route(false, vec!["../outside.rs".to_string()]);

        let plan = prepare_security_audit_plan(
            temp.path(),
            "fix this",
            RiskLane::High,
            &route,
            &security_audit_operation(),
            false,
        )
        .unwrap();

        assert_eq!(plan.audit_mode, "deep");
        assert_eq!(plan.scope, ["planned_application_or_security_boundary"]);
        assert!(plan.detected_languages.is_empty());
        assert!(plan
            .capability_blockers
            .contains(&"language_coverage_unknown".to_string()));
        assert_eq!(plan.execution_status, "not_run");
        assert!(plan.checks_run.is_empty());
    }

    #[test]
    fn plan_reports_scope_truncation_and_deserializes_older_shape() {
        let temp = tempdir().unwrap();
        let paths = (0..33)
            .map(|index| format!("src/module{index}.rs"))
            .collect::<Vec<_>>()
            .join(" ");
        let route = selected_route(false, Vec::new());
        let plan = prepare_security_audit_plan(
            temp.path(),
            &paths,
            RiskLane::Medium,
            &route,
            &security_audit_operation(),
            false,
        )
        .unwrap();

        assert_eq!(plan.scope.len(), 32);
        assert!(plan.scope_truncated);
        assert!(plan
            .capability_blockers
            .contains(&"audit_scope_truncated".to_string()));

        let mut old_shape = serde_json::to_value(&plan).unwrap();
        old_shape.as_object_mut().unwrap().remove("scope_truncated");
        for field in [
            "language_coverage",
            "stack_signals",
            "scope_exclusions",
            "unsupported_evidence",
            "planned_attack_classes",
            "coverage_gaps",
            "checks_run",
            "coverage_inventory_truncated",
            "workflow_schema_version",
            "required_phases",
            "minimum_candidate_verifiers",
            "validator_command",
            "remediation_policy",
            "planned_lifecycle_surfaces",
        ] {
            old_shape.as_object_mut().unwrap().remove(field);
        }
        let decoded: PrepareSecurityAuditPlan = serde_json::from_value(old_shape).unwrap();
        assert!(!decoded.scope_truncated);
        assert!(decoded.language_coverage.is_empty());
        assert!(decoded.stack_signals.is_empty());
        assert!(decoded.checks_run.is_empty());
        assert_eq!(decoded.workflow_schema_version, 0);
        assert!(decoded.required_phases.is_empty());
        assert_eq!(decoded.remediation_policy.max_cycles, 3);
        assert!(!decoded.remediation_policy.auto_fix_authorized);
        assert!(!decoded.remediation_policy.closure_authorized);
    }

    #[test]
    fn plan_carries_truncation_from_operation_state_paths() {
        let temp = tempdir().unwrap();
        let mut route = selected_route(false, vec!["src/module.rs".to_string()]);
        route.affected_paths_truncated = true;

        let plan = prepare_security_audit_plan(
            temp.path(),
            "fix this",
            RiskLane::Medium,
            &route,
            &security_audit_operation(),
            false,
        )
        .unwrap();

        assert!(plan.scope_truncated);
        assert!(plan
            .capability_blockers
            .contains(&"audit_scope_truncated".to_string()));
    }

    #[test]
    fn plan_detects_monorepo_languages_but_keeps_requested_scope_separate() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("python")).unwrap();
        fs::create_dir_all(temp.path().join("rust/src")).unwrap();
        fs::write(temp.path().join("python/app.py"), "def app(): pass\n").unwrap();
        fs::write(temp.path().join("rust/src/lib.rs"), "pub fn app() {}\n").unwrap();
        let route = selected_route(false, Vec::new());

        let plan = prepare_security_audit_plan(
            temp.path(),
            "fix validation in python/app.py",
            RiskLane::Medium,
            &route,
            &security_audit_operation(),
            false,
        )
        .unwrap();

        assert_eq!(plan.detected_languages, ["python", "rust"]);
        assert!(
            plan.language_coverage
                .iter()
                .find(|coverage| coverage.language == "python")
                .unwrap()
                .in_scope
        );
        assert!(
            !plan
                .language_coverage
                .iter()
                .find(|coverage| coverage.language == "rust")
                .unwrap()
                .in_scope
        );
        assert_eq!(
            plan.planned_attack_classes.len(),
            SHARED_ATTACK_CLASSES.len()
        );
        assert!(plan.checks_run.is_empty());
        assert_eq!(plan.execution_status, "not_run");
    }
}
