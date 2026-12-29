use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{
    ErrorData as McpError,
    handler::server::ServerHandler,
    model::{
        CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig,
        ToolsCapability,
    },
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use selfie::{
    config::{IgnoredKey, SelfieConfig},
    dotfile_service::port::{DeployOptions, TrackMode},
    fs::{FileMode, RealFileSystem},
    install_deploy::InstallDeployService,
    package::{
        EnvironmentConfig, ListScope, Package, PackageService, SpecService,
        event::PackageUpdateFields,
    },
    sync_service::{
        ConfirmedCommit, PrepareResult, PushFate, PushMode, PushOptions, PushWarning, SyncError,
        SyncService, is_blank_message,
    },
};
use serde::Deserialize;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::event_collector;
use crate::services::ServiceSet;

pub struct SelfieServer<S: ServiceSet> {
    /// Supplies each request's services, bound to its token.
    services: Arc<S>,
    // The services a tool method runs on when called directly; `call_tool`
    // replaces them with the request's through `for_request`.
    service: Arc<S::Package>,
    dotfile_service: Arc<S::Dotfile>,
    install_deploy_service: Arc<S::InstallDeploy>,
    sync_service: Arc<S::Sync>,
    /// Holds a token for as long as a tool call runs, so shutdown can wait for a
    /// canceled call to stop its commands.
    in_flight: TaskTracker,
    /// Keys the configuration file carried that selfie did not use.
    ///
    /// Reported through `selfie_config_get` rather than only logged: an
    /// assistant driving this server usually cannot see stderr.
    ignored_config_keys: Vec<IgnoredKey>,
}

// By hand, because a derive would require `S: Clone`, and every field is
// shared.
impl<S: ServiceSet> Clone for SelfieServer<S> {
    fn clone(&self) -> Self {
        Self {
            services: Arc::clone(&self.services),
            service: Arc::clone(&self.service),
            dotfile_service: Arc::clone(&self.dotfile_service),
            install_deploy_service: Arc::clone(&self.install_deploy_service),
            sync_service: Arc::clone(&self.sync_service),
            in_flight: self.in_flight.clone(),
            ignored_config_keys: self.ignored_config_keys.clone(),
        }
    }
}

// Every struct below refuses a field it does not name, nested ones included:
// serde drops an unknown one, so a misspelled `dry_run` would deploy for real.

/// The arguments of a tool that takes none. A call that passes one is refused.
// A tool method without a `Parameters` argument accepts and ignores anything,
// so each tool that takes no arguments takes this. `properties` is spelled out
// because schemars leaves an empty one off, and some clients require it.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("properties" = {}))]
pub struct NoParams {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackageNameParam {
    /// Name of the package
    pub package: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallParam {
    /// Name of the package to install
    pub package: String,
    /// Skip installing recommended (soft) dependencies
    #[serde(default)]
    pub skip_recommends: bool,
    /// Also deploy the dotfiles of every package this call installs or finds already installed. A conflict is skipped and reported, never overwritten
    #[serde(default)]
    pub deploy_dotfiles: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallAllParam {
    /// Report what would be installed, and install nothing
    #[serde(default)]
    pub dry_run: bool,
    /// Also deploy the dotfiles of every package that is installed when the installs end. A conflict is skipped and reported, never overwritten. With `dry_run`, report what would be deployed too
    #[serde(default)]
    pub deploy_dotfiles: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateParam {
    /// Name of the new package
    pub package: String,
    /// Install command
    pub install: String,
    /// Environment to configure
    pub environment: String,
    /// Optional check command
    #[serde(default)]
    pub check: Option<String>,
    /// Optional installed-by command
    #[serde(default)]
    pub installed_by: Option<String>,
    /// Optional dependencies
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Optional description
    #[serde(default)]
    pub description: Option<String>,
    /// Optional homepage URL
    #[serde(default)]
    pub homepage: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateParam {
    /// Name of the package to update
    pub package: String,
    /// Target environment for environment-scoped fields
    #[serde(default)]
    pub environment: Option<String>,
    /// Update package description
    #[serde(default)]
    pub description: Option<String>,
    /// Update package homepage
    #[serde(default)]
    pub homepage: Option<String>,
    /// Update install command (requires environment)
    #[serde(default)]
    pub install: Option<String>,
    /// Update check command (requires environment). Set to empty string to remove.
    #[serde(default)]
    pub check: Option<String>,
    /// Update installed-by command (requires environment). Set to empty string to remove.
    #[serde(default)]
    pub installed_by: Option<String>,
    /// Update dependencies (requires environment)
    #[serde(default)]
    pub dependencies: Option<Vec<String>>,
    /// Update recommended (soft) dependencies (requires environment)
    #[serde(default)]
    pub recommends: Option<Vec<String>>,
    /// Add a new environment configuration
    #[serde(default)]
    pub add_environment: Option<AddEnvironmentParam>,
    /// Remove an environment by name
    #[serde(default)]
    pub remove_environment: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddEnvironmentParam {
    /// Environment name
    pub name: String,
    /// Install command
    pub install: String,
    /// Optional check command
    #[serde(default)]
    pub check: Option<String>,
    /// Optional installed-by command
    #[serde(default)]
    pub installed_by: Option<String>,
    /// Optional dependencies
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Optional soft dependencies (installed after package, failures don't cascade)
    #[serde(default)]
    pub recommends: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchUpdateParam {
    /// List of package updates to apply
    pub updates: Vec<UpdateParam>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveParam {
    /// Name of the package to remove
    pub package: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListParam {
    /// List packages for all environments, not only the current one
    #[serde(default)]
    pub all_environments: bool,
    /// List only the packages that are not installed in the current environment, and those selfie could not answer for. A package with no check command is left out and counted in `no_check_count`. Cannot be combined with `all_environments`
    #[serde(default)]
    pub not_installed: bool,
    /// List only the packages in the current environment with conflicting installers, and those whose installer selfie could not look up. Cannot be combined with `all_environments` or `not_installed`
    #[serde(default)]
    pub conflicts: bool,
}

impl ListParam {
    /// The scope these parameters name.
    ///
    /// # Errors
    ///
    /// `invalid_params` when more than one is set, as the CLI refuses the flags
    /// together: checks run only for the current environment.
    fn scope(&self) -> Result<ListScope, McpError> {
        match (self.all_environments, self.not_installed, self.conflicts) {
            (false, false, false) => Ok(ListScope::CurrentEnvironment),
            (true, false, false) => Ok(ListScope::AllEnvironments),
            (false, true, false) => Ok(ListScope::NotInstalled),
            (false, false, true) => Ok(ListScope::Conflicts),
            _ => Err(McpError::invalid_params(
                "`all_environments`, `not_installed` and `conflicts` cannot be combined: checks \
                 run only for the current environment, and each names which packages to list",
                None,
            )),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OneSpecParam {
    /// Package or standalone dotfile spec to report on (reports on all if omitted)
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeployParam {
    /// Specific package or config name (deploys all if omitted)
    #[serde(default)]
    pub name: Option<String>,
    /// Show what would change without writing files
    #[serde(default)]
    pub dry_run: bool,
    /// Overwrite a conflicting target (one that exists, is untracked by selfie,
    /// and differs from the repo source). Defaults to `false`: conflicts are
    /// skipped and reported with a diff rather than silently overwritten, since
    /// the MCP path has no interactive prompt. Set `true` to overwrite it. A
    /// repository-file entry whose target is a symlink is refused, whatever
    /// this is set to.
    ///
    /// Does NOT apply to secret-bearing dotfiles — those whose content comes from
    /// a `command` or from a `source` with `vars`. Their conflicts are always
    /// reported and skipped here, whatever this is set to, because their content
    /// is a credential that was never recorded and so could not be recovered
    /// after being overwritten. Nor does it apply to a dotfile whose spec gives it an
    /// owner-only `mode`, such as "0600", whose diff is not returned.
    #[serde(default)]
    pub auto_accept: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackDotfileParam {
    /// Name of the existing package to add the file to. Give either this or `name`.
    #[serde(default)]
    pub package: Option<String>,
    /// Name for a new standalone dotfile spec. Give either this or `package`.
    #[serde(default)]
    pub name: Option<String>,
    /// Path to the file to track (the deploy target). Either `~/…` or absolute;
    /// the `~user/…` form is not supported. A path under the home directory is
    /// recorded as `~/…` either way, so the spec means the same file on every
    /// machine.
    pub file: String,
    /// Octal digits, such as "0600", to write as the entry's `mode` whatever the
    /// file's is. An owner-only one makes the entry private. When neither this nor
    /// `no_mode` is given, the entry gets the file's own mode if only its owner can
    /// access it, or if the umask would give a new file another mode.
    #[serde(default)]
    pub mode: Option<String>,
    /// Write no `mode`, whatever the file's is. The entry is then private only while
    /// just its owner can access the file. To share such a file, give `mode` "0644".
    /// Not with `mode`.
    #[serde(default)]
    pub no_mode: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncPushParam {
    /// Create a single commit for all packages instead of one for each
    #[serde(default)]
    pub batch: bool,
    /// Commit message for the single commit. Refused without batch=true, when
    /// blank, and with nothing to commit while earlier commits wait to be pushed,
    /// unless push_waiting=true.
    #[serde(default)]
    pub message: Option<String>,
    /// Per-package custom commit messages (package name → message), with names
    /// compared ignoring case. Packages not in this map use the auto-generated
    /// default. Refused with batch=true, when a message is blank, and when a
    /// name has nothing to commit while the push has other commits to push.
    // Ordered, so a refusal lists the names the same way every time.
    #[serde(default)]
    pub messages: BTreeMap<String, String>,
    /// Also commit changed files that no package owns, in a housekeeping commit or
    /// in the one commit of batch=true. Without it they are left out, and
    /// `left_out` in the result gives them.
    #[serde(default)]
    pub include_ungrouped: bool,
    /// Push commits already waiting even if `message` goes unused: with nothing
    /// to commit they are pushed, and `warnings` says the message was not used,
    /// instead of the call being refused. Does not apply to `messages`.
    #[serde(default)]
    pub push_waiting: bool,
}

// ─── Spec (definition) tools ───────────────────────────────────────────────

#[tool_router]
impl<S: ServiceSet> SelfieServer<S> {
    /// A server whose tools run on `services`.
    pub fn new(services: S, ignored_config_keys: Vec<IgnoredKey>) -> Self {
        // Never canceled: each tool call runs on `for_request`'s copy instead.
        let scoped = services.for_request(CancellationToken::new());
        Self {
            services: Arc::new(services),
            service: scoped.package,
            dotfile_service: scoped.dotfile,
            install_deploy_service: scoped.install_deploy,
            sync_service: scoped.sync,
            in_flight: TaskTracker::new(),
            ignored_config_keys,
        }
    }

    /// A copy of this server whose services run their commands under `ct`, the
    /// token of one request.
    fn for_request(&self, ct: CancellationToken) -> Self {
        let scoped = self.services.for_request(ct);
        Self {
            service: scoped.package,
            dotfile_service: scoped.dotfile,
            install_deploy_service: scoped.install_deploy,
            sync_service: scoped.sync,
            ..self.clone()
        }
    }

    /// The tracker that holds a token for each tool call still running. After the
    /// server stops, closing it and waiting on it returns once every call has
    /// finished stopping its commands.
    #[must_use]
    pub fn in_flight(&self) -> TaskTracker {
        self.in_flight.clone()
    }

    fn config(&self) -> &SelfieConfig {
        self.services.config()
    }

    #[tool(
        name = "selfie_spec_create",
        description = "Create a new package spec file. Requires name, environment, and install command; a blank install command (empty, or only whitespace, invisible characters or a comment) is refused and nothing is written. Use selfie_config_get to check the current environment. The spec is validated as selfie_spec_validate validates it, before it is written, except that its dependency graph is not resolved, including the check against the other specs for a shared target; a spec this tool creates has no dotfile entry, so that check finds nothing for it: with errors nothing is written, the call fails, and the result carries every issue under issues, each with `line` and `column` (null when it has no place in the file); warnings, such as a command that does not parse as POSIX sh, and notices, such as an environment other than the current one, are reported as a validation_result entry and the spec is still written. An issue's `category` is \"required_field\", \"invalid_value\", \"environment\", \"command_syntax\", \"url_format\", \"path_format\" or \"advisory\". The validation_result entry carries the spec's own `outcome`: \"found\" for warnings, or \"clean\" for notices alone. When the package or dotfiles directory cannot be read, or something other than a directory is at the package directory's path, the call is refused rather than reported as invalid params: the result carries status 'refused' with a reason and the directory's path under package_directory or dotfiles_directory. A package directory with nothing at its path is not refused; the first spec creates it. The name may be free and nothing could check it, so retrying with another name fails the same way. A name that breaks the spec-name rule is refused after the name is checked for a clash and before anything is written: the error result carries `kind` (\"invalid_name\"). A write the repository refused carries `kind` too, such as \"occupied\" when a file appeared at the spec's path. A name another spec already claims is refused as invalid params, and the error's `data.conflicting_paths` lists every spec file claiming it. When another file claims the name while the spec is written, the spec is still written, the call fails and every file stays. The result carries `kind` \"name_shared\", `spec_path`, the spec this call wrote, and `conflicting_paths`, every spec file claiming the name. Rename or remove all but one."
    )]
    async fn spec_create(
        &self,
        Parameters(params): Parameters<CreateParam>,
    ) -> Result<CallToolResult, McpError> {
        // The caller named this install command, so a blank one is a mistake to
        // refuse, not a placeholder to warn about as validation does.
        if selfie::package::is_blank_command(&params.install) {
            let payload = event_collector::failure_payload(
                &selfie::package::event::OperationFailure::BlankInstallCommand,
            );
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                serde_json::to_string_pretty(&payload).unwrap_or_default(),
            )]));
        }
        let mut environments = selfie::package::Environments::new();
        environments.insert(
            params.environment,
            EnvironmentConfig::new(
                params.install,
                params.check,
                params.installed_by,
                params.dependencies,
                Vec::new(),
            ),
        );

        let file_path = self
            .config()
            .package_directory()
            .join(format!("{}.yml", params.package));

        let package = Package::new(
            params.package,
            params.homepage,
            params.description,
            Vec::new(),
            None,
            environments,
            file_path,
        );

        let stream = match self.service.create(package).await {
            Ok(stream) => stream,
            Err(e) => return namespace_refusal(e, NameCheck::SpecCreate),
        };
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_spec_update",
        description = "Update fields of an existing spec. Environment-scoped fields (install, check, installed_by, dependencies) require the environment parameter. A blank install command (empty, or only whitespace, invisible characters or a comment), set or in add_environment, is refused and nothing is saved. The whole updated spec is validated as selfie_spec_validate validates it, against the other specs too. Two specs that deploy one target are an error; one the update brings in, such as by giving a spec with no environment its first or by removing the environment an unknown key had a deploy refuse it in, writes nothing as below, and one the spec already had is reported and does not stop the update. When the spec has a dotfile entry, each place the check could not read is a warning row in `data`, as selfie_spec_validate reports it, and a dotfiles spec of the same name that does not load is reported as a `spec_skipped` row with `level` \"warning\", which describes that file, not the call: the package spec claims the name, so selfie would not use the file anyway. An error on a field the update wrote, or one the save would refuse whatever the update wrote (an unknown key in the file), writes nothing: the call fails, and the result carries every issue under `issues`, each with `level`, `category`, `field`, `message`, `suggestion`, `line` and `column`, as selfie_spec_create's does; `line` and `column` are null for an issue on a field the update changed, which has no place in the file yet. An error on any other field was already in the spec and does not stop the update. Every other issue the updated spec has, warnings, notices, and such an error on a field the update did not write, is reported as a validation_result entry in `data`, sent before the spec is saved, so it is there even when the save fails. The call's own `result.outcome` says how the update went; the entry's `outcome` is the spec's own, as selfie_spec_validate scores it: \"clean\" for notices alone, \"found\" for warnings, or \"failed\" for an error the update left in place. A save the repository refused carries `kind`: \"changed_since_load\" means the file changed after selfie read it and nothing was written, so the same call can be made again."
    )]
    async fn spec_update(
        &self,
        Parameters(params): Parameters<UpdateParam>,
    ) -> Result<CallToolResult, McpError> {
        // Map check/installed_by: empty string means "remove", non-empty means "set"
        let check = params
            .check
            .map(|v| if v.is_empty() { None } else { Some(v) });
        let installed_by = params
            .installed_by
            .map(|v| if v.is_empty() { None } else { Some(v) });

        let add_environment =
            params
                .add_environment
                .map(|ae| selfie::package::event::AddEnvironment {
                    name: ae.name,
                    install: ae.install,
                    check: ae.check,
                    installed_by: ae.installed_by,
                    dependencies: ae.dependencies,
                    recommends: ae.recommends,
                });

        let fields = PackageUpdateFields {
            description: params.description,
            homepage: params.homepage,
            install: params.install,
            check,
            installed_by,
            dependencies: params.dependencies,
            recommends: params.recommends,
            environment: params.environment,
            add_environment,
            remove_environment: params.remove_environment,
        };

        let stream = self.service.update(&params.package, fields).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_spec_update_batch",
        description = "Update multiple specs in a single call. Each entry has the same fields as selfie_spec_update, and an entry that would leave its spec invalid fails with `issues` in its `result`, as selfie_spec_update does. An entry whose update reported anything about the spec carries selfie_spec_update's validation_result entry under `validation_result`, whether or not the save succeeded; an entry with nothing to report has no such key. An entry whose update sent warnings, such as a spec the check against other specs could not read, carries them under `warnings`, as the `warning` and `spec_skipped` rows selfie_spec_update returns in `data`; an entry with none has no such key. A `spec_skipped` row there has `level` \"warning\", which describes the file it names, not the update. An entry whose save the repository refused carries `kind` in its `result`, as selfie_spec_update's does, so a \"changed_since_load\" entry can be sent again on its own. When any entry fails, the call is an ERROR result with the same body (`total`, `succeeded`, `failed` and `results`), so read `results` for which ones. Prefer this over calling selfie_spec_update repeatedly."
    )]
    async fn spec_update_batch(
        &self,
        Parameters(params): Parameters<BatchUpdateParam>,
    ) -> Result<CallToolResult, McpError> {
        let mut results: Vec<serde_json::Value> = Vec::new();

        for update in params.updates {
            let package_name = update.package.clone();
            let check = update
                .check
                .map(|v| if v.is_empty() { None } else { Some(v) });
            let installed_by = update
                .installed_by
                .map(|v| if v.is_empty() { None } else { Some(v) });
            let add_environment =
                update
                    .add_environment
                    .map(|ae| selfie::package::event::AddEnvironment {
                        name: ae.name,
                        install: ae.install,
                        check: ae.check,
                        installed_by: ae.installed_by,
                        dependencies: ae.dependencies,
                        recommends: ae.recommends,
                    });

            let fields = PackageUpdateFields {
                description: update.description,
                homepage: update.homepage,
                install: update.install,
                check,
                installed_by,
                dependencies: update.dependencies,
                recommends: update.recommends,
                environment: update.environment,
                add_environment,
                remove_environment: update.remove_environment,
            };

            let stream = self.service.update(&package_name, fields).await;
            let result = event_collector::collect_events(stream).await;

            let mut entry = serde_json::json!({
                "package": package_name,
                "success": result.success,
                "result": result.data["result"],
            });
            // What validation had to say about the updated spec, which is sent before
            // the save and so is here even when the save failed.
            if let Some(validation) = event_collector::validation_result_rows(&result.data).first()
            {
                entry["validation_result"] = (*validation).clone();
            }
            // What the update could not check or use, as the single call reports it,
            // so an entry is never cleaner than that call's result.
            let warnings = event_collector::warning_rows(&result.data);
            if !warnings.is_empty() {
                entry["warnings"] = warnings.into_iter().cloned().collect();
            }
            results.push(entry);
        }

        let succeeded = results.iter().filter(|r| r["success"] == true).count();
        let failed = results.len() - succeeded;

        let output = serde_json::json!({
            "total": results.len(),
            "succeeded": succeeded,
            "failed": failed,
            "results": results,
        });

        let content = vec![ContentBlock::text(
            serde_json::to_string_pretty(&output).unwrap_or_default(),
        )];
        if failed > 0 {
            Ok(CallToolResult::error(content))
        } else {
            Ok(CallToolResult::success(content))
        }
    }

    #[tool(
        name = "selfie_spec_remove",
        description = "Remove a spec file. Warning: this is permanent and may break dependent packages. A spec file selfie could not trust to show whether it depends on the removed package, such as one that does not parse, is reported as a `spec_skipped` row with `level` \"error\", `path`, `kind`, `reason`, and `line`/`column` where the kind has a location. The level describes that file, not the call: the row does not fail the removal, but the list of dependent packages may be incomplete, so tell the user which files were not fully checked. A removal the repository refused carries `kind`: \"changed_since_load\" means the file changed after selfie read it and nothing was removed."
    )]
    async fn spec_remove(
        &self,
        Parameters(params): Parameters<RemoveParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.remove(&params.package).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_spec_info",
        description = "Get detailed definition info about a specific package including environments, dependencies, and commands. Does not check runtime installation status. `dotfiles` lists every dotfile entry with its content source (`kind` file, template with var names, command, or invalid, with the reason in `error`), and `deploy_commands` counts the commands `selfie dotfiles deploy` would run in the current environment to produce them; nothing is run to report either. When 'selfie dotfiles deploy' would refuse the spec in the current environment, `refusal` carries the reason, `environments` and `dotfiles` are empty because the file cannot be trusted to say what it declares, and `deploy_commands` is 0 because a deploy would run nothing; the call still succeeds. `refusal_elsewhere` carries the reason a deploy would refuse the spec in another environment, when it would there and not here."
    )]
    async fn spec_info(
        &self,
        Parameters(params): Parameters<PackageNameParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.spec_info(&params.package).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_spec_validate",
        description = "Validate a single spec file for correctness. The package directory is searched first, then the dotfiles directory for a standalone dotfile spec. When the package spec of that name could not be loaded, the call fails over it, and a dotfiles spec it keeps out of use is still checked: it has a `validation_result` row, or, when it does not load either, a `spec_skipped` row with `level` \"warning\", `path`, `kind`, `reason`, and `line`/`column` where the kind has a location. A dotfile entry whose `mode` disagrees with its repository file's execute bit is a warning on that entry's `mode`, or a notice when the current environment does not deploy the entry, because only another environment has it or an entry of this one overrides it; a deploy uses the mode. A `mode` that does not let the owner read the target is judged the same way. So is, on the entry's `source`, an owner-only repository file whose entry has no `mode`, whose target others may then access, except that it is a notice when the umask keeps others out of new files; `suggestion` gives the mode. Returns validation issues at three levels: errors, warnings, and informational notices. An issue's `category` is \"required_field\", \"invalid_value\", \"environment\", \"command_syntax\", \"url_format\", \"path_format\", \"dependency\" or \"advisory\"; branch on it. Each issue carries a `level` field — do not filter on the word 'error' or 'warning' alone, or you will drop the notice reporting that 'selfie dotfiles deploy' executes commands for this package's dotfiles. An issue's place in the file is `line` and `column`, both null when it has none. Each `validation_result` row carries the validated file's `path` and the spec's own `outcome`: \"clean\", \"found\" (warnings) or \"failed\" (errors). A spec with warnings is a successful call with status 'found'; a notice alone leaves it 'success'. A spec with errors is an error result with status 'failed', whose message counts its errors and warnings; its issues are still in the data rows. Every result carries `outcome`: \"clean\", \"found\" or \"failed\", or \"canceled\" for a canceled call. The spec is also checked against the other specs, as selfie_spec_validate_all checks them: two specs that deploy one target in an environment are an error on each, naming both, and the call reports the named spec's own entries only. A spec that could not be read takes no part. When the named spec has a dotfile entry in any environment it declares, the call names each place it could not check as a warning row, saying why, and reports a warning about the dotfiles directory, such as one that is not there, as selfie_spec_validate_all does; a spec with no dotfile entry cannot collide and hears neither. For a package spec with such an entry, a dotfiles spec of the same name that does not load is reported as a `spec_skipped` row with `level` \"warning\", which describes that file, not the call: the package spec claims the name, so selfie would not use the file anyway. None of that changes the named spec's result. A package spec is also resolved as 'selfie package install' resolves it, in every environment it declares: a dependency cycle, including one through recommends, a missing dependency, or a dependency that cannot be installed there, such as one with no entry for that environment, is an error in the current environment and a notice in another, and a recommend install would skip is a warning in the current environment and a notice in another, each with category \"dependency\"."
    )]
    async fn spec_validate(
        &self,
        Parameters(params): Parameters<PackageNameParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.validate(&params.package, None).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_spec_list",
        description = "List all specs for the current environment with name, description, and environments. A spec that loaded but that 'selfie dotfiles deploy' would refuse in the current environment, such as one whose `environments:` a misspelled or anchor-named key shadows, is left out of the specs and listed in the summary's `refused` array with `package`, `path`, `kind` (\"unknown_top_level_keys\", \"unknown_environment_keys\", \"unchecked_top_level\", \"no_environments\" or \"ambiguous_name\", one row per file of a name several spec files claim; branch on it, knowing that a spec refused for several reasons carries the first one's kind, and its `reason` names them all) and `reason`. A spec that could not be loaded is reported as structured fields — `kind` (\"yaml\", \"io\", \"unreadable\", \"irregular_file\", \"refused\" or \"invalid_name\"), `reason`, and `line`/`column` where the kind has a location. Branch on `kind`; `reason` is prose for display, not for matching. Fast — no commands executed."
    )]
    async fn spec_list(&self, _: Parameters<NoParams>) -> Result<CallToolResult, McpError> {
        let stream = SpecService::list(&*self.service, false).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_spec_validate_all",
        description = "Validate all spec files for correctness: the package specs and the standalone dotfile specs in the dotfiles directory, read as 'selfie dotfiles deploy' reads them. Every spec is validated, whatever environments it declares, and reports what selfie_spec_validate reports for it, including a notice for a package spec with no entry for the current environment. A dotfiles spec whose name a package spec claims is not used, and a `warning` row names it; it is validated only when that package spec is the one claiming the name and could not be loaded, and its `validation_result` row then has the package spec's name and its own `path`, or it has a `spec_skipped` row when it does not load either. A name several files claim fails the run and is reported as a `package_refused` row with `package`, `paths` (every file claiming the name), `kind` \"ambiguous_name\" and `reason`. A dotfiles directory that cannot be listed fails the run with a warning naming it. Returns per-spec validation issues at three levels: errors, warnings, and informational notices. An issue's `category` is \"required_field\", \"invalid_value\", \"environment\", \"command_syntax\", \"url_format\", \"path_format\", \"dependency\" or \"advisory\"; branch on it. Each issue carries a `level` field — do not filter on the word 'error' or 'warning' alone, or you will drop the notice reporting that 'selfie dotfiles deploy' executes commands for a package's dotfiles. An issue's place in the file is `line` and `column`, both null when it has none. Each `validation_result` row carries the validated file's `path` and the spec's own `outcome`: \"clean\", \"found\" (warnings) or \"failed\" (errors). A spec that could not be loaded is reported as a `spec_skipped` row. Its `level` is \"error\" for a file selfie would use and \"warning\" for a dotfiles spec whose name a package spec claims, which selfie would not use anyway: an \"error\" row fails the run, and a \"warning\" row does not. It also carries `path`, `kind` (\"yaml\", \"io\", \"unreadable\", \"irregular_file\", \"refused\" or \"invalid_name\"), `reason`, and `line`/`column` where the kind has a location. Branch on `kind`; `reason` is prose for display, not for matching. A run with warnings but no errors is a successful call with status 'found'. A run with a spec that has errors, a `spec_skipped` row whose `level` is \"error\", or a name several files claim is an error result with status 'failed', whose message counts each. Each package spec is also resolved as 'selfie package install' resolves it, in every environment it declares: a dependency cycle, including one through recommends, a missing dependency, or a dependency that cannot be installed there, such as one with no entry for that environment, is an error in the current environment and a notice in another, and a recommend install would skip is a warning in the current environment and a notice in another, each with category \"dependency\". Fast — no commands executed."
    )]
    async fn spec_validate_all(&self, _: Parameters<NoParams>) -> Result<CallToolResult, McpError> {
        let stream = SpecService::validate_all(&*self.service).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    // ─── Package (runtime) tools ───────────────────────────────────────────

    #[tool(
        name = "selfie_package_check",
        description = "Check if a package is installed in the current environment by running its configured check command. A check command that exits non-zero for any reason, a kill included, means the package is not installed: a successful call with status 'found'. No check command, selfie's own timeout, or a command that could not be started comes back as an ERROR result. The `check_result` row's `status` is \"installed\", \"not installed\", \"no check command defined\", \"error\" or \"timed out\". For \"not installed\", `exit_code` is the check's exit code (null when it ended on a signal, and on every other status); 127 and 126 are the shell's codes for a command in the check it could not find or execute, which is also the expected answer for a check such as `~/.local/bin/jq --version` before the tool is installed. For \"error\" and \"timed out\", `kind` says why the check gave no answer: \"canceled\", \"could_not_start\", \"working_directory_unusable\", \"timed_out\", \"input_required\" or \"result_unreadable\"; `reason` says it in prose, and `working_directory` names the directory for \"working_directory_unusable\". For a timeout, `timeout_seconds` and `limit` say how long the command ran and which limit stopped it, which here is always \"total\". Each is null otherwise; branch on `kind`. A check that timed out or could not enter its working directory fails the call with the same `kind`, \"timed_out\" (with `command`, `timeout_seconds` and `limit`) or \"working_directory_unusable\" (with `command` and `working_directory`). A blank check command (empty, or only whitespace, invisible characters or a comment) counts as no check command. Every result carries `outcome`: \"clean\", \"found\" or \"failed\", or \"canceled\" for a canceled call."
    )]
    async fn package_check(
        &self,
        Parameters(params): Parameters<PackageNameParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.check(&params.package).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_package_installed_by",
        description = "Report where a package was installed from and flag conflicting installers (e.g., installed via both npm and homebrew). A conflict, or a package nothing provides, is a successful call with status 'found'. An installed-by command that fails, or a package with no installed-by command, comes back as an ERROR result with status 'failed'; a blank installed-by command (empty, or only whitespace, invisible characters or a comment) counts as none. An `installed_by_result` row for an installed-by check whose command could not run keeps `status` \"with errors\" and adds why: `kind` is \"canceled\", \"could_not_start\", \"working_directory_unusable\", \"timed_out\", \"input_required\" or \"result_unreadable\"; `reason` says it in prose, and `working_directory` names the directory for \"working_directory_unusable\". For a timeout, `timeout_seconds` and `limit` say how long the command ran and which limit stopped it, which here is always \"total\". Each is null otherwise, including a row for a spec selfie could not load or an environment the spec does not configure, whose `details.error` says why; branch on `kind`. Every result carries `outcome`: \"clean\", \"found\" or \"failed\", or \"canceled\" for a canceled call."
    )]
    async fn package_installed_by(
        &self,
        Parameters(params): Parameters<PackageNameParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.installed_by(&params.package).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_package_installed_by_all",
        description = "Report where every package for the current environment was installed from, and flag conflicting installers. Returns per-package installed-by results. A package with no installed-by command is skipped. An `installed_by_result` row for an installed-by check whose command could not run keeps `status` \"with errors\" and adds why: `kind` is \"canceled\", \"could_not_start\", \"working_directory_unusable\", \"timed_out\", \"input_required\" or \"result_unreadable\"; `reason` says it in prose, and `working_directory` names the directory for \"working_directory_unusable\". For a timeout, `timeout_seconds` and `limit` say how long the command ran and which limit stopped it, which here is always \"total\". Each is null otherwise, including a row for a spec selfie could not load or an environment the spec does not configure, whose `details.error` says why; branch on `kind`. A conflict, or a package nothing provides, anywhere in the run is a successful call with status 'found'. An installed-by check that could not run comes back as an ERROR result with status 'failed', and a spec left out (one that could not be loaded, or that selfie will not read) as an ERROR result with status 'refused' and a `refused` count. A spec selfie will not read is reported, before any installed-by command runs, as a `package_refused` row per package, with `package`, `paths` (its spec file, or every loaded file claiming the name), `kind` (\"unknown_top_level_keys\", \"unknown_environment_keys\", \"unchecked_top_level\", \"no_environments\" or \"ambiguous_name\", for a name several spec files claim where one of them declares this environment, is refused whole or failed to parse; branch on it, knowing that a spec refused for several reasons carries the first one's kind, and its `reason` names them all) and `reason` (prose, shared by every package refused for it). Every result carries `outcome`: \"clean\", \"found\" or \"failed\", or \"canceled\" for a canceled call. A spec that could not be loaded is reported as a `spec_skipped` row with `level` \"error\", `path`, `kind` (\"yaml\", \"io\", \"unreadable\", \"irregular_file\", \"refused\" or \"invalid_name\"), `reason`, and `line`/`column` where the kind has a location. Branch on `kind`; `reason` is prose for display, not for matching."
    )]
    async fn package_installed_by_all(
        &self,
        _: Parameters<NoParams>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.installed_by_all().await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_package_install_all",
        description = "Install every package in the current environment whose check command says it is not installed, each with its dependencies first, one at a time. Call it with dry_run=true first and show the user what it would install: a dry run runs the check commands and no install command, and gives an `install_planned` row per package in install order, with `required_by` naming the package that needs it when it is there only as a dependency. A real run can take many minutes and returns nothing until it ends. It goes on past a failure, and tries each package once: a package that needs one that failed is not tried. Recommended packages are not followed; one that is not installed is installed as a package of its own. A real run gives a row per package: `install_settled` with `settled` \"installed\", \"already_installed\" (an earlier install in the run provided it) or \"unconfirmed\" (its install command succeeded and its check gave no answer); `install_failed` with `error` and the fields a failed selfie_package_install result carries, such as `kind`, `stderr` and `run_in_terminal`; and `install_not_tried` with `needs`, the package that failed. A dry run gives an `install_failed` row for a package that cannot be installed here. The result lists package names in `installed` (in a dry run, what would be), `dependencies` (others installed because one of those needs them), `failed`, `not_tried` and `no_check` (left out because they have no check command), and carries `dry_run` and `not_installed_count`, how many the checks said were missing. `unanswered` lists `{package, kind, reason}` for a package left out because its check gave no answer or its spec could not be used, and for one that installed and whose check then gave no answer; any such row makes `status` \"found\". Any package failed or not tried makes the call an ERROR result with status 'failed'; the others are still installed, and calling it again tries only what is still missing. Every result carries `outcome`: \"clean\", \"found\" or \"failed\", or \"canceled\" for a canceled call. With deploy_dotfiles=true it goes on to deploy the dotfiles of every package its check says is installed and every one this call installed, also when some failed; with dry_run=true as well, it previews both. The rows are then those of the install followed by those of selfie_dotfiles_deploy, with a `dotfiles_of_package` row, `{package}`, ahead of each package's. No conflict is overwritten: each is skipped and reported in a `dotfile_conflict` row, and the user settles it with selfie_dotfiles_deploy, given that package as `name`, or by running `selfie dotfiles deploy <package>` in a terminal. Without a name either one deploys every spec, those outside this install included. The result then has other fields: `install` and `dotfiles` are what selfie_package_install_all and selfie_dotfiles_deploy would have returned as their `result` (`dotfiles` is null when no deploy began, because the call was refused under sudo or the install read no spec; its `status` is \"nothing_deployed\" when no package ended the call installed, so nothing was deployed; its `outcome` is \"failed\" when the package directory could not be read after the install, and `dotfiles_not_deployed` is then empty because selfie cannot tell which packages have dotfiles), `dotfiles_not_deployed` lists `{package, reason, deploy_command}` for each package left out that has dotfiles in this environment, with `reason` \"not_installed\", \"no_check_command\" or \"no_check_answer\" and `deploy_command` the command the user runs to deploy it: for \"not_installed\" the same install again, which installs it and deploys its dotfiles, and otherwise `selfie dotfiles deploy <package>` (null only when no shell command can carry the name), and `status` (\"success\", \"found\" or \"failed\") and `outcome` are the worse of the two. A skipped conflict does not fail the call; a refused or failed entry does."
    )]
    async fn package_install_all(
        &self,
        Parameters(params): Parameters<InstallAllParam>,
    ) -> Result<CallToolResult, McpError> {
        let result = if params.deploy_dotfiles {
            let run = self
                .install_deploy_service
                .install_all(params.dry_run)
                .await;
            event_collector::collect_install_and_deploy(run).await
        } else {
            let stream = self.service.install_all(params.dry_run).await;
            event_collector::collect_events(stream).await
        };
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_package_install",
        description = "Install a package using its configured method for the current environment. Its recommended packages install after it: one that fails is reported in a `recommend_failed` row and does not fail the call. Before anything installs, the package, each dependency and each recommend is judged installable here: one with an install command is; one whose install command is blank (empty, or only whitespace, invisible characters or a comment, such as the `# TODO` placeholder of a spec the CLI's `selfie spec create` wrote) is only if its check command says it is already installed, and that check runs first; one with neither, or with no entry for this environment, is refused with an ERROR result naming it and the package that requires it, and nothing installs. If the install command succeeds but the check still says not installed, the call fails with `kind` \"not_installed_after_install\", carrying the install command's `stdout` and `stderr`, each cut to its first and last 1000 bytes, and nothing after it installs. If the check gives no answer (it timed out, or its result could not be read), the install may have worked: `status` is \"found\" and `unanswered` lists `{package, kind, reason}`. A check that could not start, or could not enter its working directory, fails the call. This server has no terminal, so a command that asks for input there, such as the password `sudo` wants, is ended and fails the call with `kind` \"input_required\"; `run_in_terminal` then holds the command to give the user, who runs it where they can type, and asks for the same `skip_recommends` and `deploy_dotfiles`. A recommend never changes the call's result: each of these is a `recommend_failed` row or a warning. An install command is stopped after `command_timeout` seconds without output, so one that keeps printing has no time limit. The command's output is never returned while it runs, nor when the install succeeds. A failed command's result says why in `kind`, beside `command`: \"execution_failed\" (it exited non-zero, or was killed by a signal) adds `exit_code` (null for a signal), and `stdout` and `stderr`, each cut to its first and last 1000 bytes; \"timed_out\" adds `timeout_seconds` and `limit` (\"silence\" for an install command, \"total\" for a check), and, only when the install command itself was stopped and selfie had collected its output, `stdout` and `stderr` as it had printed them, each cut to its first and last 1000 bytes; a check that timed out, before or after the install, carries neither; \"working_directory_unusable\" adds `working_directory`. A `recommend_failed` row names the recommend in `recommend` and carries the same fields as the call's own failure would, `package` included when that failure names one (a dependency of the recommend can be what failed), with `run_in_terminal` naming the recommend and leaving out its own recommends, which this call does not install either. Canceling the call, which a client does with `notifications/cancelled`, stops the command; MCP gives a canceled call no result, so the client receives none. With deploy_dotfiles=true it goes on to deploy the dotfiles of the package, its dependencies and its recommends, each one that this call installed or found already installed, also when the install failed part way. The rows are then those of the install followed by those of selfie_dotfiles_deploy, with a `dotfiles_of_package` row, `{package}`, ahead of each package's. No conflict is overwritten: each is skipped and reported in a `dotfile_conflict` row, and the user settles it with selfie_dotfiles_deploy, given that package as `name`, or by running `selfie dotfiles deploy <package>` in a terminal. Without a name either one deploys every spec, those outside this install included. The result then has other fields: `install` and `dotfiles` are what selfie_package_install and selfie_dotfiles_deploy would have returned as their `result` (`dotfiles` is null when no deploy began, because the call was refused under sudo or the install read no spec; its `status` is \"nothing_deployed\" when no package ended the call installed, so nothing was deployed; its `outcome` is \"failed\" when the package directory could not be read after the install, and `dotfiles_not_deployed` is then empty because selfie cannot tell which packages have dotfiles), `dotfiles_not_deployed` lists `{package, reason, deploy_command}` for each package left out that has dotfiles in this environment, with `reason` \"not_installed\", \"no_check_command\" or \"no_check_answer\" and `deploy_command` the command the user runs to deploy it: for \"not_installed\" the same install again, which installs it and deploys its dotfiles, and otherwise `selfie dotfiles deploy <package>` (null only when no shell command can carry the name), and `status` (\"success\", \"found\" or \"failed\") and `outcome` are the worse of the two. A skipped conflict does not fail the call; a refused or failed entry does."
    )]
    async fn package_install(
        &self,
        Parameters(params): Parameters<InstallParam>,
    ) -> Result<CallToolResult, McpError> {
        let options = selfie::package::InstallOptions {
            skip_recommends: params.skip_recommends,
        };
        let result = if params.deploy_dotfiles {
            let run = self
                .install_deploy_service
                .install(&params.package, options)
                .await;
            event_collector::collect_install_and_deploy(run).await
        } else {
            let stream = self.service.install(&params.package, options).await;
            event_collector::collect_events(stream).await
        };
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_package_list",
        description = "List packages with installation status. Set all_environments=true to list packages for all environments, not only the current one. Set not_installed=true to list only the packages that are not installed, with those selfie could not answer for; it cannot be combined with all_environments. It leaves out each package with no check command, whose installation state is unknown: when `no_check_count` is not 0, list without not_installed to see which they are. Set conflicts=true to list only the packages with conflicting installers, with those whose installer selfie could not look up, which it also lists in `unanswered`; it cannot be combined with either. \
The summary's `total_packages`, `not_installed_count`, `no_check_count` (packages with no check command) and `conflicts_count` cover every package listed, including rows not_installed=true or conflicts=true leaves out. \
`installed_by` says where the package's programs (its spec's `executables`, or the package's own name) were installed from. It is null when none was found, as for an app or a font. Otherwise its `state` is \"clean\", \"conflict\" (a program has copies from two installers, one came from an installer the install command does not name, or the programs came from different ones) or \"unknown\" (selfie could not read the login shell's PATH; `kind` and `reason` say why). When known, `programs` lists each program's `name` and `from`, empty when it was not found; each entry of `from` has an `installer`, or a null `installer` and the `folder` selfie does not recognize. `expected` lists the installers the install command names. \
Each `package_list_item` row's `status` is \"installed\", \"not installed\", \"no check command defined\", \"error\" or \"timed out\". For \"not installed\", `exit_code` is the check's exit code (null when it ended on a signal, and on every other status); 127 and 126 are the shell's codes for a command in the check it could not find or execute, which is also the expected answer for a check such as `~/.local/bin/jq --version` before the tool is installed. For \"error\" and \"timed out\", `kind` says why the check gave no answer: \"canceled\", \"could_not_start\", \"working_directory_unusable\", \"timed_out\", \"input_required\", \"result_unreadable\" or \"internal\" (a fault in selfie, not in the check command); `reason` says it in prose, and `working_directory` names the directory for \"working_directory_unusable\". For a timeout, `timeout_seconds` and `limit` say how long the check ran and which limit stopped it, which here is always \"total\". Each is null otherwise. A package with no entry in this environment, listed under all_environments=true, has a null `status`, `kind` and `reason`. A row's `command` is its check command, null when it has none. \
`unanswered` and `errors` list `{package, kind, reason}`. `unanswered` holds each package selfie could not answer for (a check with no answer, a spec that does not parse or is refused) and makes `status` \"found\"; `errors` holds selfie's own failures (`kind` \"internal\") and fails the call. \
A spec that could not be loaded is reported in the summary's invalid_packages, with its kind, reason and location. \
A spec that loaded but that selfie will not read is listed in the summary's `refused` array, with `package`, `path`, `kind` (\"unknown_top_level_keys\", \"unknown_environment_keys\", \"unchecked_top_level\", \"no_environments\" or \"ambiguous_name\", one row per file of a name several spec files claim; branch on it, knowing that a spec refused for several reasons carries the first one's kind, and its `reason` names them all) and `reason`, \
and is not counted in total_packages. Without all_environments=true, a spec is refused when 'selfie dotfiles deploy' would refuse it in the current environment; \
with all_environments=true, when a key in any environment cannot be trusted or a package spec declares no environment. A result that completed carries `steps`, `{completed, total}`, the operation's step count; no message carries a count, and a result with status 'failure' carries none. \
Rows are in package-name order, as `selfie package list` prints them."
    )]
    async fn package_list(
        &self,
        Parameters(params): Parameters<ListParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = PackageService::list(&*self.service, params.scope()?).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_package_status",
        description = "Check runtime installation status for a specific package in the current environment. Fails, naming the reason, when selfie will not read the package's spec. The package's own row and each `dependency_statuses` and `recommend_statuses` row carry `status` (\"installed\", \"not installed\" or \"unknown\"), `exit_code` (the check's exit code for \"not installed\", where 127 and 126 are the shell's codes for a command it could not find or execute; null when the check ended on a signal, and on every other status), and for an unknown one `kind`, `reason` and the fields its kind adds; branch on `kind`; `reason` is prose. `kind` is \"not_found\" (no spec has the name), \"unloadable\" (a spec has it and could not be loaded; `failure` carries the parse failure's `kind`, `reason` and `line`/`column`), \"ambiguous_name\" (several files claim the name; `conflicting_paths` lists them), \"package_directory_unreadable\", \"refused\" (`refusal` is `{kind, reason}`: the refusal's kind, labeled as a `package_refused` row labels it, and its reason), \"not_in_environment\", \"no_check_command\", or why the check gave no answer: \"canceled\", \"could_not_start\", \"working_directory_unusable\", \"timed_out\", \"input_required\" or \"result_unreadable\". An unknown row whose lookup returned an error no lookup is expected to return has a null `kind`, and its `reason` is that error's sentence. For \"working_directory_unusable\", `working_directory` names the directory, and for a timeout `timeout_seconds` and `limit` say how long the check ran and which limit stopped it. Each field that does not apply is null. `installed_by` says where the package's programs (its spec's `executables`, or the package's own name) were installed from. It is null when none was found, as for an app or a font. Otherwise its `state` is \"clean\", \"conflict\" (a program has copies from two installers, one came from an installer the install command does not name, or the programs came from different ones) or \"unknown\" (selfie could not read the login shell's PATH; `kind` and `reason` say why). When known, `programs` lists each program's `name` and `from`, empty when it was not found; each entry of `from` has an `installer`, or a null `installer` and the `folder` selfie does not recognize. `expected` lists the installers the install command names. `unanswered` and `errors` (each `{package, kind, reason}`) cover the package and its dependencies, not its recommends. Every unknown row except \"no_check_command\" and \"not_in_environment\" goes in `unanswered` and makes `status` \"found\"; an unexpected lookup error (`kind` null) goes in `errors` and fails the call."
    )]
    async fn package_status(
        &self,
        Parameters(params): Parameters<PackageNameParam>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.service.status(&params.package).await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    // ─── Config tools ──────────────────────────────────────────────────────

    #[tool(
        name = "selfie_config_get",
        description = "Get the current selfie configuration including environment, package directory, dotfiles directory, state directory, and settings. `dotfiles_directory` and `state_directory` are the paths in effect: the configured one, or the default when none is set (beside the package directory, and `~/.local/state/selfie`). Both are reported whether or not a directory is at them; the dotfile tools say what is at a configured one when it is not a directory. `state_directory` is selfie's own and is created on the first write that needs it, whether configured or defaulted. `state_directory` is null when neither a setting nor a home directory gives it a value, or when the configured value is not an absolute path. `shell_fallback` is null when selfie runs commands with the shell `SHELL` names; otherwise it names that shell (`shell`, null when `SHELL` is unset or empty) and says which commands run with `/bin/sh -l` instead: every command for `kind` `unsupported` or `unset`, and only those producing dotfile content for `content_unsupported`."
    )]
    async fn config_get(&self, _: Parameters<NoParams>) -> Result<CallToolResult, McpError> {
        let config_data = serde_json::json!({
            "environment": self.config().environment(),
            "package_directory": self.config().package_directory().display().to_string(),
            // The path in effect rather than the configured one, so a consumer
            // reads the same shape whether or not the default applies. Whether
            // it exists is the dotfile tools' answer to give, and they do.
            "dotfiles_directory": self.config().dotfiles_directory().display().to_string(),
            "state_directory": selfie::fs::state_directory(
                &RealFileSystem,
                self.config().state_directory().map(|p| p.as_path()),
            )
            .ok()
            .map(|directory| directory.display().to_string()),
            "command_timeout_secs": self.config().command_timeout().as_secs(),
            // Always present, empty when the file is clean, so a consumer can
            // read the same shape every time.
            "ignored_config_keys": self
                .ignored_config_keys
                .iter()
                .map(|ignored| serde_json::json!({
                    "key": ignored.key(),
                    "message": ignored.message().to_string(),
                    "suggestion": ignored.suggestion(),
                }))
                .collect::<Vec<_>>(),
            // Null when selfie runs commands with the shell `SHELL` names.
            // Reported here rather than only logged, since an assistant
            // driving this server usually cannot see stderr.
            "shell_fallback": self.services.shell_fallback().map(|fallback| serde_json::json!({
                "kind": fallback.kind(),
                "shell": fallback.shell().map(|shell| shell.display().to_string()),
                "message": fallback.to_string(),
            })),
        });
        Ok(CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string_pretty(&config_data).unwrap_or_default(),
        )]))
    }

    // ─── Config deploy tools ──────────────────────────────────────────────

    #[tool(
        name = "selfie_dotfiles_deploy",
        description = "Deploy dotfiles to their target locations. Omit name to deploy all. A name is matched against package file names, ignoring case, the way selfie_package_install resolves one; a name matching no package, or naming a spec that could not be loaded, comes back as an ERROR result with status 'failure' and nothing deployed, and a `reason` field of \"not_found\", \"maybe_in_unlistable_directory\", \"maybe_in_uncheckable_directory\", \"not_loaded\" or \"ambiguous\" (several spec files, such as bat.yml and bat.yaml, claim the name, so none is used, whatever they declare; a `conflicting_paths` field lists them); branch on `reason`, not on `error`. The two directory reasons differ in what is known: \"unlistable\" means a directory is there and its entries could not be read, \"uncheckable\" means the path could not be classified at all, so whether a directory is there is unknown. Conflicts (a target that exists, is untracked by selfie, and differs from the repo source — e.g. a second machine with its own edits) are skipped and reported with a diff, never overwritten, unless you pass auto_accept=true, and auto_accept never writes through a repository-file entry's symlinked target, which is refused. A file with different content that appears at a target while a deploy is writing it is left in place and reported as a conflict with a `warning` row, even with auto_accept=true; the next call handles it as any existing target. On a volume or sandbox without an exclusive rename, selfie only looks once more just before writing, which narrows that window rather than closing it. Secret-bearing dotfiles — content from a `command`, or from a `source` with `vars` — are an exception: their conflicts are ALWAYS reported and skipped, auto_accept has no effect on them, and their content is never returned. A `dotfile_conflict` row carries `diff` for a repository file, with whatever stands before an `@` in a URL or an address shown as `***`, since it may be a credential (an email address or a `package@version` loses its start too), control characters shown as escapes such as `\\u{1b}`, and the middle of a long diff cut out. It carries `hidden`, `{reason, message, resolved_lines, current_lines}`, instead where the content is not returned; the other is null. `hidden.reason` is \"secret_bearing_entry\", \"private_entry\" for a repository file whose entry in the spec has an owner-only `mode` (\"0600\", for example), or \"owner_only_file\" when the entry has no `mode` and only the user can access the target or the repository file, since any of them may hold a credential; no parameter returns that diff. An entry whose `mode` gives the group or others anything returns its diff whatever the target's mode is. A `warning` row names a repository file whose execute bit disagrees with its entry's `mode`; the mode is used. Another names an owner-only repository file whose entry has no `mode`, when the target is or may be open to others; it gives the `mode` to add to the entry. auto_accept has no effect on such a conflict, which is always reported and skipped: only the user can accept it, by running `selfie dotfiles deploy <name>` in a terminal. The user can see the diff by running `selfie dotfiles deploy --dry-run --show-private-diffs <name>`, which without a name shows the private diffs of every spec; leave that to them, since the output is the file's content. `declined` says whether an interactive resolver answered and declined the conflict; this server supplies none, so it is always false here. dry_run=true previews without running any provider command, so it cannot say whether a secret-bearing entry would change. An entry left as it is comes back as a `dotfile_skipped` row whose `reason` is \"up_to_date\", \"in_sync\", \"permissions_tightened\", \"mode_only\" (its content was up to date and only the mode changes, which the next row gives), \"dry_run\" or \"secret_dry_run\"; a \"secret_dry_run\" row also carries `commands`, how many commands the deploy would run, and `link`, `{kind, destination}` with `kind` \"none\" or \"symlink\" for a link the deploy would replace (`destination` null when it could not be read). Other rows carry null for both. An entry with a `mode` in its spec has that mode set on its target by every deploy; when the target had another mode, a `dotfile_mode_set` row follows the entry's own row with `target`, `found` and `wanted` (octal strings such as \"0600\") and `dry_run`, true when the mode was only previewed. A conflict left in place loses at once the permissions the entry's mode does not give, reported as a `dotfile_mode_set` row, and is given none: when the mode would give some, a `dotfile_mode_pending` row with `target`, `found` (the mode it stays at), `wanted` and `until` (\"conflict_resolved\") follows, and accepting the conflict sets `wanted`. The same happens to the target of an entry whose `command` or `vars` did not run or failed, beside its `dotfile_failed` or `dotfile_refused` row and in a dry run, with \"content_settled\" as `until`. If selfie refuses any entry — an unrecognized key, two or more entries that deploy to the same target in this environment, whether of one package or of several specs, packages or standalone dotfiles (every one of them is refused, one `dotfile_refused` row each, and none is written; deploying one package by name refuses its entry when another spec deploys there too), a target it will not write to or cannot read (a repository-file entry's symlinked target is always refused, even one whose content already matches; a secret-bearing entry's link is replaced instead, and reported in a `warning` row), a source it cannot read — or, when deploying all, cannot read a dotfiles directory that is there or cannot classify the path at all, or finds several spec files in one directory claiming one name where one failed to parse or declares dotfiles for this environment (none of them deploys) or a spec file it could not load, the call comes back as an ERROR result with status 'refused' and a non-zero `refused` count, even though the rest of the run carried on; a conflict is reported instead as a conflict and is not a refusal. Each refused entry is a `dotfile_refused` row with `package`, `spec_target` (the target as the package file spells it), `condition` (what selfie found: \"collision\", \"invalid_entry\", \"target_rule\", \"escapes\", \"in_repository\" (a secret-bearing entry whose target would land in the package or dotfiles directory, or elsewhere in the git repository that holds the specs where git tracks or does not ignore the target or the '.selfie-*' temporary file written beside it), \"symlink\", \"irregular\", \"directory\", \"not_a_directory\", \"absent\", \"unreadable\", \"undetermined\" or \"earlier_program_failed\"; branch on it), `location` (where it found it: \"entry\", \"source\", \"template\", \"target\" or \"above_target\") and `message` (prose for display). An entry selfie tried to deploy where an operation it ran failed is a `dotfile_failed` row instead, with `package`, `spec_target`, `operation` (\"resolve\", \"backup\", \"write\" or \"permission_fix\"; branch on it), `error` (the error, as prose) and `message`; a run with a failed entry and no refused one comes back as an ERROR result with status 'failed'. Every deploy result that completes carries both counts, `refused` and `failed`, whatever its status ('success', 'refused' or 'failed'); when both are non-zero the status is 'refused'. A run that stops early (status 'failure', as when stop_on_error stops it) or is canceled carries neither count, as it carries no `steps`. A package refused whole (an unrecognized top-level or environment key, a top level that could not be re-read, no environment declared, or a name several spec files claim) is reported before anything deploys as a `package_refused` row per package, with `package`, `paths` (its spec file, or every file claiming the name), `kind` (\"unknown_top_level_keys\", \"unknown_environment_keys\", \"unchecked_top_level\", \"no_environments\" or \"ambiguous_name\"; branch on it, knowing that a spec refused for several reasons carries the first one's kind, and its `reason` names them all) and `reason` (prose, shared by every package refused for it). With stop_on_error set, any such package stops the call before anything deploys. Once a provider command fails, later entries running the same program (the first word of a command or of a template binding, after any leading NAME=value assignments) are refused without running, each in a `dotfile_refused` row with `condition` \"earlier_program_failed\": they share one cause, such as a locked vault, and did not run, so fix that one failure rather than each entry. Entries running another program still run. If `dotfiles_directory` is set and no directory is at that path, a `warning` row says what is there instead — nothing, a file, a symlink whose destination is gone, or a path running through a non-directory — and the call carries on without standalone dotfiles. A spec that could not be loaded is reported as a `spec_skipped` row. Its `level` is \"error\" for a file selfie would use and \"warning\" for a dotfiles spec whose name a package spec claims, which is not a refusal. It also carries `path`, `kind` (\"yaml\", \"io\", \"unreadable\", \"irregular_file\", \"refused\" or \"invalid_name\"), `reason`, and `line`/`column` where the kind has a location. Branch on `kind`; `reason` is prose for display, not for matching. A deploy state file that exists but cannot be read, is empty, or does not parse is refused: the call comes back as an ERROR result with status 'failure' whose message names the file and the remedy, and nothing is deployed; a dry run warns instead and previews against an empty state. So is a deploy state selfie cannot write: the state is written back before the call's first write of any kind (a secret-bearing file, a backup, a deployed file or a record), and when that fails the call is an ERROR result with nothing written. A call that writes nothing is not stopped by it. A dry run warns when the state directory's permissions would stop a real run, and previews. A write that fails later anyway (a full disk, for example) stops the run after that one file, and the failure names it. A file selfie deployed that no entry deploys to any more in this environment (its target changed, or its entry or package was removed) is reported as a `dotfile_orphaned` row with `source`, `target` and `package` (null when the record does not name one) and counted in the result's `orphan_count`; selfie never deletes it, and it is not an error. With a name, only that package's orphans are reported. Once such a file is gone, a non-dry run drops selfie's record of it. The same file under another spelling (a symlinked directory, or a case-only change on a case-insensitive volume) is not an orphan. When selfie cannot see every entry (a spec it could not load or use, a package it refused, a dotfiles directory it could not read or that is missing, no home directory, or no package deploying anything in this environment), orphans are not judged and a `warning` row names the reason, so an `orphan_count` of 0 then means unjudged, not none. Targets are not compared with a spec file selfie could not load, one of several spec files claiming one name, or a dotfiles directory it could not read, so a `warning` row names them: one row naming every one when deploying all (as `packages/<file>`, `dotfiles/<file>` or \"the dotfiles directory\"), or one row each, saying why, for a named package. There is no such row when nothing deploys in this environment or when stop_on_error stopped the run. A result that completed carries `steps`, `{completed, total}`, the operation's step count; no message carries a count, and a result with status 'failure' carries none. Every row that names a dotfile's source (`dotfile_deploying`, `dotfile_deployed`, `dotfile_skipped`, `dotfile_conflict` and `dotfile_orphaned`) carries `kind`: \"file\", \"template\", \"command\" or \"recorded\" (an old record naming no base directory). The kind says which of the other source fields apply: `source` is the file's full path, with a template's var names, or the command; `base` (\"packages\" or \"dotfiles\") and `relative_path` give the file relative to the directory it was read from, and `vars` lists a template's var names. An orphan's full path joins its recorded path to the directory configured now, so after `package_directory` or `dotfiles_directory` changes it names the new one; an orphan whose record names no base directory has a null `source` and gives `recorded_source`, the spelling the record holds."
    )]
    async fn selfie_dotfiles_deploy(
        &self,
        Parameters(params): Parameters<DeployParam>,
    ) -> Result<CallToolResult, McpError> {
        let options = DeployOptions {
            dry_run: params.dry_run,
            auto_accept: params.auto_accept,
            conflict_resolver: None,
        };

        use selfie::dotfile_service::port::DotfileService;
        let stream = if let Some(name) = &params.name {
            self.dotfile_service.deploy(name, options).await
        } else {
            self.dotfile_service.deploy_all(options).await
        };

        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_dotfiles_list",
        description = "List the dotfile mappings `selfie dotfiles deploy` would use, with `package` (the spec file's name, which `name` takes), environment (null for shared entries, or the environment name for environment-specific ones), target, `mode` (an octal string such as \"0600\", or null for an entry without one), and where the content comes from. Omit name to list every spec; with one, only that spec's entries and its own refusal are returned, nothing is said of any other spec, a dotfiles directory that cannot be read is a `warning` row that does not fail the call once the name is found, and a spec that declares no dotfiles gives no entries. A name is matched, and one that finds no spec selfie can use fails with a `reason`, as selfie_dotfiles_deploy describes. `kind` is one of \"file\" (a repository file, given in `source`), \"template\" (a repository file in `source` rendered by substituting the named values in `vars`), \"command\" (the whole file is the stdout of `command`), or \"invalid\". For template and command entries only the var names and the command string are returned — never a resolved value, and no command is executed. If `dotfiles_directory` is set and no directory is at that path, a `warning` row says what is there instead — nothing, a file, a symlink whose destination is gone, or a path running through a non-directory — and the call carries on without standalone dotfiles. A dotfiles directory that is there and cannot be read, or whose path cannot be classified at all, fails the call: a `warning` row names it, and the result is an ERROR with status 'failure', since the listing would be missing every standalone dotfile. A package directory that cannot be read fails it too. A spec whose top level or any environment selfie will not trust, or a package spec that declares no environment, is left out of the entries and listed in the row's `refused` array with `package`, `path`, `kind` (\"unknown_top_level_keys\", \"unknown_environment_keys\", \"unchecked_top_level\", \"no_environments\" or \"ambiguous_name\", one row per file of a name several spec files claim, since none of them deploys; branch on it, knowing that a spec refused for several reasons carries the first one's kind, and its `reason` names them all) and `reason`. A listing with any `refused` row, or a spec that does not parse, is a successful call with status 'found' and `outcome` \"found\", with the package in `unanswered`, and it still lists everything it could read. An invalid entry in a spec it could read stays a row with status 'success'. A spec this tool could not load is reported as a `spec_skipped` row carrying its `kind`, `path` and `line`/`column`, the same shape every other tool uses. Its `level` is \"error\" for a file selfie would use and \"warning\" for a dotfiles spec whose name a package spec claims, which leaves nothing unanswered. The level describes the file, not the call, which succeeds with either. Branch on `kind`; `reason` is prose for display, not for matching. Fast — no commands executed."
    )]
    async fn selfie_dotfiles_list(
        &self,
        Parameters(params): Parameters<OneSpecParam>,
    ) -> Result<CallToolResult, McpError> {
        use selfie::dotfile_service::port::DotfileService;

        let stream = match &params.name {
            Some(name) => self.dotfile_service.list_of(name).await,
            None => self.dotfile_service.list().await,
        };
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_dotfiles_drift",
        description = "Check deployed dotfiles for drift between repo sources and targets. Omit name to check every spec; with one, only that spec's entries and the orphans last deployed from it are reported and counted, another spec selfie could not use or refuses whole, or a dotfiles directory it could not read, is a `warning` row and no refusal once the name is found, giving selfie_dotfiles_deploy the same name deploys only that spec, and a spec with no dotfiles in this environment is a `warning` row, with status 'success' unless the check finds an orphan last deployed from it or cannot judge a target recorded for it. A name is matched, and one that finds no spec selfie can use fails with a `reason`, as selfie_dotfiles_deploy describes. Returns per-file drift status: each drifted target is one `dotfile_drift_detected` row. Its `drift_type` is \"repo_changed\", \"target_changed\", \"both_changed\", \"not_tracked\" (the target exists and does not match, and selfie has no record of deploying it), \"matches_not_recorded\" (selfie has no record of it, but the target already matches; not drift, so alone it leaves the status 'success', and selfie_dotfiles_deploy records it without changing the file) or \"new\" (never deployed, with nothing at the target; selfie_dotfiles_deploy deploys it, and the message counts it apart from drift), or null when only the mode differs. selfie_dotfiles_deploy redeploys a drifted entry too, but where the target changed it reports a conflict and leaves it unless `auto_accept` is true and the entry is not private. Its `mode` is `{found, wanted}` (octal strings such as \"0600\") when the target's mode is not the one the entry's `mode` names, and null otherwise; an entry with no `mode` in its spec is compared by content alone. A check that found drift, a new entry or an orphan, or that warned it could not judge a recorded target for orphans, is a successful call with status 'found' and `outcome` \"found\", and `unjudged_count` counts the targets it could not judge. When no package deploys anything in this environment, a check without a name has nothing to judge: the warning still names the recorded targets, and the status stays 'success'. With a name, the recorded targets of that spec count in `unjudged_count`. A check that found none of these has status 'success'. If drift refuses to check something — a spec it could not load (reported as a `spec_skipped` row whose `level` is \"error\"), a name several spec files in one directory claim where one of them failed to parse or has dotfiles for this environment (a name claimed only by install-only files is left to `selfie_package_install`, and a `dotfiles/` file under a name `packages/` claims only warns), a package a deploy would refuse whole (reported before any entry is checked as a `package_refused` row per package, with `package`, `paths` (its spec file, or every file claiming the name), `kind` (\"unknown_top_level_keys\", \"unknown_environment_keys\", \"unchecked_top_level\", \"no_environments\" or \"ambiguous_name\"; branch on it, knowing that a spec refused for several reasons carries the first one's kind, and its `reason` names them all) and `reason` (prose, shared by every package refused for it)), an entry a deploy would refuse (including two or more entries, of one spec or of several, that deploy to the same target), a source that escapes the package directory or cannot be read, a target that is a symlink (whether or not its content matches), a fifo, socket or device node, a directory, below a component that is not a directory (`condition` \"not_a_directory\", rather than `not_tracked` drift), or that cannot be read (each reported as a `dotfile_refused` row with no drift row, and left out of the total), or a dotfiles directory that cannot be read or cannot be classified — the call comes back as an ERROR result with status 'refused' and a non-zero `refused` count, even though the rest of the check ran. Each refused entry is a `dotfile_refused` row with `package`, `spec_target` (the target as the package file spells it), `condition` (what selfie found: \"collision\", \"invalid_entry\", \"target_rule\", \"escapes\", \"in_repository\" (a secret-bearing entry whose target would land in the package or dotfiles directory, or elsewhere in the git repository that holds the specs where git tracks or does not ignore the target or the '.selfie-*' temporary file written beside it), \"symlink\", \"irregular\", \"directory\", \"not_a_directory\", \"absent\", \"unreadable\", \"undetermined\" or \"earlier_program_failed\"; branch on it), `location` (where it found it: \"entry\", \"source\", \"template\", \"target\" or \"above_target\") and `message` (prose for display). A secret-bearing entry (a `command`, or a `source` with `vars`) whose mode differs from its `mode` is a `dotfile_drift_detected` row with a null `drift_type`, its content not compared; any other is reported as a `dotfile_skipped` row with `reason` \"unverifiable\" (and null `commands` and `link`) and counted in the result's `unverified_count` field; it is unverifiable by design, is not a refusal, and does not make the result an error. If `dotfiles_directory` is set and no directory is at that path, a `warning` row says what is there instead — nothing, a file, a symlink whose destination is gone, or a path running through a non-directory — and the call carries on without standalone dotfiles. A spec that could not be loaded is reported as a `spec_skipped` row. Its `level` is \"error\" for a file selfie would use and \"warning\" for a dotfiles spec whose name a package spec claims, which is not a refusal. It also carries `path`, `kind` (\"yaml\", \"io\", \"unreadable\", \"irregular_file\", \"refused\" or \"invalid_name\"), `reason`, and `line`/`column` where the kind has a location. Branch on `kind`; `reason` is prose for display, not for matching. A deploy state file that exists but cannot be read, is empty, or does not parse is reported as a `warning` row and the check carries on as though nothing had been deployed, so every entry then shows as untracked. One selfie could not write is reported as a `warning` row too, and an entry with no record is then \"not_tracked\", since selfie_dotfiles_deploy would stop before recording it. A file selfie deployed that no entry deploys to any more in this environment is reported as a `dotfile_orphaned` row with `source`, `target` and `package` (null when the record does not name one) and counted in the result's `orphan_count`; it is neither drift nor a refusal, and selfie never deletes it. The same file under another spelling (a symlinked directory, or a case-only change on a case-insensitive volume) is not an orphan. When selfie cannot see every entry (a spec it could not load or use, a package it refused, a dotfiles directory it could not read or that is missing, no home directory, or no package deploying anything in this environment), orphans are not judged and a `warning` row names the reason, so an `orphan_count` of 0 then means unjudged, not none. Targets are not compared with a spec file selfie could not load, one of several spec files claiming one name, or a dotfiles directory it could not read, so one `warning` row names every one (as `packages/<file>`, `dotfiles/<file>` or \"the dotfiles directory\"), unless no package deploys anything in this environment. A result that completed carries `steps`, `{completed, total}`, the operation's step count; no message carries a count, and a result with status 'failure' carries none. Every row that names a dotfile's source (`dotfile_deploying`, `dotfile_deployed`, `dotfile_skipped`, `dotfile_conflict` and `dotfile_orphaned`) carries `kind`: \"file\", \"template\", \"command\" or \"recorded\" (an old record naming no base directory). The kind says which of the other source fields apply: `source` is the file's full path, with a template's var names, or the command; `base` (\"packages\" or \"dotfiles\") and `relative_path` give the file relative to the directory it was read from, and `vars` lists a template's var names. An orphan's full path joins its recorded path to the directory configured now, so after `package_directory` or `dotfiles_directory` changes it names the new one; an orphan whose record names no base directory has a null `source` and gives `recorded_source`, the spelling the record holds."
    )]
    async fn selfie_dotfiles_drift(
        &self,
        Parameters(params): Parameters<OneSpecParam>,
    ) -> Result<CallToolResult, McpError> {
        use selfie::dotfile_service::port::DotfileService;
        let stream = match &params.name {
            Some(name) => self.dotfile_service.check_drift_of(name).await,
            None => self.dotfile_service.check_drift().await,
        };
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_dotfiles_track",
        description = "Start tracking a file. Give exactly one of `package` and `name`: a call with neither or both is refused as invalid params and writes nothing. `package` adds the file to that existing package: it is copied beside the package's spec, which gets an entry for it. `name` makes it a standalone dotfile: it is copied into the dotfiles directory, with a new YAML spec of that name. The entry gets a `mode` when only the file's owner can access it (0600, for example) or when the umask would give a new file another mode; `mode` and `no_mode` override that. The result's `mode` is the one the entry has, or null. An owner-only one makes the entry private, as does no `mode` for a file only its owner can access: the copy is owner-only, and a `warning` row says its content will be committed with the repository; tell the user, since the file may hold a credential. A file already tracked is a success that changes nothing, and a failure when `mode` or `no_mode` asks for something other than what its entry has. With `name`, a name another spec already claims is refused as invalid params, and the error's `data.conflicting_paths` lists every spec file claiming it. The call fails, writing nothing, when another spec, a package or a standalone dotfile, already has an entry for the file in any environment, since a deploy refuses two specs deploying one file; the error names that spec. A spec that could not be loaded, or one of several spec files claiming one name, may also track the file; each is named in a `warning` row and the track goes on. With `name`, it also fails, writing nothing, when no readable directory is at the dotfiles directory path — nothing there, something that is not a directory, a symlink whose destination is gone, or a directory whose entries cannot be read, since a directory selfie cannot read may already hold the name — or when the package directory cannot be read or something other than a directory is at its path (status 'refused' with package_directory). With either, it fails, writing nothing, when a deploy state file exists that cannot be read, is empty, or does not parse; the message names the file and the remedy. It also fails, writing nothing, when the deploy state cannot be written back before the copy is made. A spec that cannot be saved has its copy removed again, or, where that removal also fails, the failure names the file to delete. Two outcomes are partial. With `name`, when another spec takes the name while this one is written, the call fails and removes nothing: the copy stays, since either spec may use it, and so does a spec that was written. If this track's spec was written, all but one of the files must be renamed or removed; the deployment is not recorded, and selfie_dotfiles_deploy records it once one file claims the name. The result then carries `kind` \"name_shared\", `spec_path`, the spec this call wrote, and `conflicting_paths`, every spec file claiming the name. When the deploy state cannot be written at the end, the copy and the spec entry are in place and only the record is missing, and the failure names both files. Call selfie_dotfiles_deploy to finish it; tracking again records nothing."
    )]
    async fn selfie_dotfiles_track(
        &self,
        Parameters(params): Parameters<TrackDotfileParam>,
    ) -> Result<CallToolResult, McpError> {
        use selfie::dotfile_service::port::DotfileService;

        let mode = track_mode(params.mode.as_deref(), params.no_mode)?;
        let result = match (&params.package, &params.name) {
            (Some(package), None) => {
                let stream = self
                    .dotfile_service
                    .track_for_package(package, &params.file, mode)
                    .await;
                event_collector::collect_events(stream).await
            }
            (None, Some(name)) => {
                let stream = match self
                    .dotfile_service
                    .track_standalone(name, &params.file, mode)
                    .await
                {
                    Ok(stream) => stream,
                    Err(e) => return namespace_refusal(e, NameCheck::DotfilesTrack),
                };
                event_collector::collect_events(stream).await
            }
            (Some(_), Some(_)) => {
                return Err(McpError::invalid_params(
                    "`package` and `name` contradict each other. Give one of them.",
                    None,
                ));
            }
            (None, None) => {
                return Err(McpError::invalid_params(
                    "Nothing says where the file belongs. Give `package` to add it to an existing \
                     package, or `name` to make it a standalone dotfile.",
                    None,
                ));
            }
        };
        Ok(tool_result(result))
    }

    // ─── Sync tools ────────────────────────────────────────────────────────

    #[tool(
        name = "selfie_sync_status",
        description = "Get git repository status and dotfile drift summary. Returns uncommitted changes, remote tracking state, and drifted dotfiles. The `sync_repo_status` row counts each changed path once by what pushing it would record: `added_count` (on disk and not in the last commit), `modified_count` and `deleted_count` (gone from disk) sum to the number of changed paths, and `staged_count` counts the changed paths that are staged, a staged deletion included, apart from that sum. Its `upstream` says whether the branch has a remote branch to sync with: \"tracked\" comes with `ahead` and `behind`, as of the last fetch or pull, since this tool does not fetch. Any other value has neither count and carries `upstream_message`, which says what to do: \"uncounted\" (the upstream is configured and `git fetch` keeps no copy of it, as in a single-branch clone) leaves selfie_sync_push and selfie_sync_pull working; \"no_upstream\" (the branch has none), \"no_remote\" (nor has the repository a remote) and \"detached_head\" (HEAD is on no branch) each make selfie_sync_pull refuse with the same label as `kind`, and the last two make selfie_sync_push refuse as well, while with \"no_upstream\" the user's git settings decide whether selfie_sync_push can push, and \"upstream_gone\" (the configured upstream was not on the remote at the last fetch) makes selfie_sync_push create it. The row has a `push` field only when the user's git settings (`branch.<name>.pushRemote`, `remote.pushDefault` or `push.default`) send a push somewhere other than the upstream. Then `ahead` counts what waits to be pushed there as of the last fetch from that remote or push to it (selfie_sync_pull fetches from the upstream's remote alone), not what the upstream lacks, `behind` is still about the upstream, `push_remote` and `push_branch` name where a push goes, and `upstream_remote` and `upstream_branch` name the upstream. `push` is \"counted\" when `ahead` is there. Any other value has no `ahead` and carries `push_message`: \"not_there\" (nothing here says that the remote has the branch, and selfie_sync_push creates it unless it does), \"uncounted\" (`git fetch` keeps no copy of it) and \"unresolved\" (git refuses to push under these settings, for the reason in the message, or the settings name a place nothing here knows of). `push_refspecs_message`, present when the push remote has a `remote.<name>.push` setting, says that the setting is not counted: git then sends what it says, and `ahead` or `push` can be about something else. Its `private_files` lists the changed files that may hold a credential, each with `path`, `reason` and `refusal`: \"private_entry\" when a spec's entry copies the file with an owner-only `mode` (\"0600\", for example), \"owner_only_file\" when an entry with no `mode` copies it and only the user can access it, or the target the entry deploys it to in this environment, or \"refused_entry\" when selfie refuses the entry, for an unknown key or an invalid `mode` for example, so what it was meant to say is unknown; `refusal` then says why, and is null otherwise. A push sends the content to the remote, so when the list is not empty, show it to the user and ask before calling selfie_sync_push. `unread_specs` is null, or `{paths, message}` naming the specs that do not load when changed files below them could be private too; relay `message` and ask in the same way. Everything the drift check warned about (`warning` rows), every package it refused whole (`package_refused` rows), every entry it refused (`dotfile_refused` rows, with `package`, `spec_target`, `condition`, `location` and `message`, as selfie_dotfiles_drift describes them) and every spec it could not load (`spec_skipped` rows, with `level` as selfie_dotfiles_drift describes it) is included ahead of the summary, in the order drift reported them; those rows limit what the summary covers. The one exception is selfie_dotfiles_drift's `warning` row naming the specs no target was compared with: it names what `spec_skipped` and `refused_count` already cover, so it is neither included nor counted. Which targets drifted is included, but not the drift type of each; selfie_dotfiles_drift reports that per entry, and selfie_dotfiles_deploy deploys the new ones and redeploys the drifted ones. The `sync_drift_summary` row carries `refused_count`, what the drift check refused to check, including each spec it could not load, and `warned`, the count of warnings that named work the check could not complete, one for each `warning` row, each `package_refused` row and each `dotfile_refused` row, including the \"Drift check failed\" warning status sends when the check fails outright; a non-zero value in either means the summary covers less than the repository. It also carries `unverified_count`, the secret-bearing entries drift reported without verifying, since checking one would run its commands; they are unverifiable by design and do not make the summary incomplete. `new_count` counts the entries never deployed, with nothing at their targets, and `new_targets` lists those targets; `drifted_targets` lists what drifted and leaves the new ones out. `matches_not_recorded_count` counts the entries selfie has no record of deploying whose targets already match, which are not drift. `total_deployed` counts only entries that were compared, all of these included. `orphan_count` counts orphaned targets, which are neither drift nor a gap in the check, `unjudged_count` counts recorded targets the check could not judge for orphans, and `drift_outcome` is the drift check's own verdict: \"clean\", \"found\" (drift, a new entry, an orphan, or an unjudged target found) or \"failed\" (it refused something, failed, or reported no result). A \"failed\" drift check makes the result an error, with `status` \"refused\" and a `refused` count when it refused something and \"failed\" otherwise, while drift alone leaves it \"success\". A failed git step's result carries `step` and `kind`, as selfie_sync_pull's does."
    )]
    async fn selfie_sync_status(
        &self,
        _: Parameters<NoParams>,
    ) -> Result<CallToolResult, McpError> {
        let stream = self.sync_service.status().await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_sync_push",
        description = "Commit changed package specs and dotfile sources, then push to the remote. There is no dry run; selfie_sync_status reports what has changed without writing anything, and its `private_files` names the files to ask the user about before pushing. Creates one commit per changed package by default; use batch=true for a single commit, or 'messages' for custom per-package messages. A message the push could not use is refused before anything is committed, with status 'error', no `kind`, and a `message` naming the argument: 'message' without batch=true, 'messages' with it, a blank message, a name in 'messages' with nothing to commit, or 'message' with nothing to commit while commits already made wait to be pushed. When commits are waiting, that refusal says how many, and a call without the message pushes them. push_waiting=true pushes them even though 'message' goes unused, and `warnings` says it was not used; use it for a push that runs unattended, such as a scheduled one. It changes no other push and does not apply to 'messages'. With nothing to commit and nothing waiting, neither is refused: the call succeeds with status 'nothing_to_push'. Each commit's `sync_commit_created` row lists its `files`, each with its `path` and a `change` of \"added\", \"modified\" or \"deleted\"; show the user what was committed. The rows cover only the commits this call made: `result` says whether the push went through, and commits an earlier call left waiting are pushed without rows here. Changed files that no package owns are committed only with include_ungrouped=true, with or without batch; otherwise they are left out, and so is a package's file that takes the place of a deleted one no package owns. `left_out`, present when any changed path is not committed, has one row per `reason` (\"no_package\", \"replaces_unowned\", \"nested_repository\", \"removed_from_index\" or \"matches_last_commit\") with the `count` of its paths and `paths`, the first 20 of them. Each commit records only the files in its group: anything else the user had staged stays staged and uncommitted. Commits are signed when the repository's git configuration says to; git hooks do not run. Files are staged as `git add` stages them, so the repository's filters apply. Refuses before staging anything, with `kind` \"no_remote\" or \"detached_head\", when a push has nowhere to go. A push goes where the user's git settings send it, which can be another remote than selfie_sync_pull uses, and what is waiting is counted there. When there are changes to commit and the branch has no upstream, or selfie_sync_status gives a `push` other than \"counted\", it first asks git with `git push --dry-run`, so such a push contacts the remote twice, and commits nothing with `kind` \"push_refused\" (git refuses; `message` carries its reason, which often names the command that sets an upstream, the user's to run), \"branch_not_sent\" (git would push other branches and not this one), \"push_rejected\" or \"remote_unreachable\" (the remote could not be asked). An upstream that is configured and gone from the remote is created by the push. A clean tree is pushed too when selfie_sync_status names the upstream `upstream_gone`, `uncounted` or `no_upstream`, or gives a `push` other than \"counted\", since what the remote lacks is not known. Stops at the first package it cannot stage or commit and pushes nothing, with `kind` \"not_as_listed\" when the commit would not do what was listed, because a file changed or git records it in another way, or \"removed_since_listed\" when a new file was taken out of git's index after it was listed: the user may not want it pushed, and the next push adds it again unless it is deleted or ignored, so ask before calling this again. During a merge, rebase or similar git operation or with unresolved conflicts it stages nothing of that package, while a commit failing after staging, such as on a signing error, leaves that package's files staged. Packages committed before it stay committed locally, as every commit does when the push itself fails, and are pushed by the next call that gets past the failure; leave their names out of its 'messages', since they have nothing left to commit. Never committed, whatever the flags, and given in `left_out`: a git repository inside this one, a newly added submodule included, unless the last commit has it as a submodule; a file removed from git's index that is still on disk and not ignored, which the user has to run `git add` on to keep or ignore to stop tracking (an ignored one is committed as deleted and stays on disk, and needs include_ungrouped=true when no package owns it; either way, a commit already made that holds the file is pushed with its content); and a file that is on disk what the last commit has, though something else is staged. `warnings`, present when there are any, holds sentences to relay to the user: one names every committed file that a spec's entry copies with an owner-only `mode` (\"0600\", for example), which may hold a credential, and which has been pushed when the call succeeds; another does so for an entry with no `mode` when only the user can access the file or its target, another for an entry whose `mode` is not a valid one, another names each staged file, neither on disk nor in a commit, that staging the commits drops from git's index because a file or directory in them takes its place, and another names the specs that do not load, whose files may be private too. A call that refuses a message commits nothing, and that warning names the files a push would commit. When a changed spec fails validation, the error result also carries `failures`: one per file, with `path` and `issues`, each issue with `level`, `category`, `field`, `message`, `suggestion`, `line` and `column`. Its `category` is a validation category or \"name_collision\", \"file_error\", \"parse_error\" or \"deploy_refusal\". A failed git step's result carries `step`, such as \"push\", and `kind`, git's error as a label: \"branch_not_sent\" means `git push` succeeded without sending the current branch, whose commits stay on this machine; \"push_rejected\" means the remote has commits this machine lacks; selfie_sync_pull only fast-forwards, so it refuses while this machine has commits of its own, and the user has to merge or rebase with git before pushing again. A git error before any commit is made carries `kind` too, such as \"not_a_repo\", but no `step`; a validation or privilege refusal carries no `kind`."
    )]
    async fn selfie_sync_push(
        &self,
        Parameters(params): Parameters<SyncPushParam>,
    ) -> Result<CallToolResult, McpError> {
        let (options, messages) = match push_request(params) {
            Ok(request) => request,
            Err(refusal) => return Ok(refused_messages(&refusal, &[])),
        };

        // Phase 1: Prepare commits
        let prepare_result = match self.sync_service.prepare_push(&options, &|_| {}).await {
            Ok(result) => result,
            // Worded here so that the refusal names the arguments.
            Err(SyncError::UnusedMessage { ahead, warnings }) => {
                let refusal = format!(
                    "`message` has no commit to go on: there is nothing to commit{}",
                    waiting_commits(ahead, "`message`, or with `push_waiting` true,")
                );
                return Ok(refused_messages(&refusal, &warnings));
            }
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    serde_json::to_string_pretty(&push_error_json(&e)).unwrap_or_default(),
                )]));
            }
        };

        if prepare_result.pending_commits.is_empty() && prepare_result.ahead == Some(0) {
            let mut data = serde_json::json!({
                "status": "nothing_to_push",
                "message": if prepare_result.leaves_files_out() {
                    "No package has changes — nothing to push"
                } else {
                    "Working tree is clean — nothing to push"
                },
                "warnings": warning_texts(&prepare_result.warnings, PushFate::GoingAhead),
            });
            let left_out = left_out_rows(&prepare_result.warnings);
            if !left_out.is_empty() {
                data["left_out"] = left_out.into();
            }
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                serde_json::to_string_pretty(&data).unwrap_or_default(),
            )]));
        }

        // After the clean-tree answer, which pushes nothing, and ahead of pushing
        // commits already made, which would drop the message.
        if let Err(refusal) = match_messages(&messages, &prepare_result) {
            return Ok(refused_messages(&refusal, &prepare_result.warnings));
        }

        // Apply custom messages from the `messages` parameter
        let confirmed_commits: Vec<ConfirmedCommit> = prepare_result
            .pending_commits
            .into_iter()
            .map(|c| {
                let message = messages
                    .get(&c.name.to_lowercase())
                    .map_or(c.message, |given| given.message.clone());
                ConfirmedCommit {
                    files: c.files,
                    message,
                }
            })
            .collect();

        // Phase 2: Execute commits and push (also pushes existing ahead commits)
        let warnings = warning_texts(&prepare_result.warnings, PushFate::GoingAhead);
        let left_out = left_out_rows(&prepare_result.warnings);
        let stream = self.sync_service.execute_push(confirmed_commits).await;
        let mut result = event_collector::collect_events(stream).await;

        // Include warnings from prepare phase in the result
        if !warnings.is_empty()
            && let serde_json::Value::Object(ref mut map) = result.data
        {
            map.insert("warnings".to_string(), serde_json::json!(warnings));
            if !left_out.is_empty() {
                map.insert("left_out".to_string(), left_out.into());
            }
        }

        Ok(tool_result(result))
    }

    #[tool(
        name = "selfie_sync_pull",
        description = "Fetch and fast-forward merge from remote. Refuses if anything is staged, a staged deletion included, and refuses when this machine has commits the remote lacks, since it only fast-forwards. Staged changes refuse with `kind` \"staged_changes\" and `step` \"check_status\", and commits of its own with `kind` \"diverged\" and `step` \"fast_forward\", as does `kind` \"merge_commit_strategy\", when the branch's git merge options name a strategy that makes a merge commit. A branch with no upstream refuses before the fetch with `step` \"check_status\" and `kind` \"no_upstream\", \"no_remote\" or \"detached_head\", and an upstream the fetch did not find on the remote refuses with `step` \"fetch\" and `kind` \"upstream_gone\". When an earlier fetch left commits of that upstream here that the branch lacks, those are merged instead, and a `warning` row says that the upstream is gone. selfie itself never removes a ref; the fetch follows the user's git `fetch.prune` settings. When the remote-tracking branch an earlier fetch left is still there, the message names the command that removes it, which is the user's to run, and until then selfie_sync_status compares with that branch, as selfie_sync_push does when it pushes to the upstream. For each refusal the `error` is the same sentence the CLI prints. `kind` \"not_fast_forwarded\" means the merge ran and left the branch somewhere else than the remote's commit; the `error` says where. A failed git step's result carries `step`, such as \"fetch\", and `kind`, git's error as a label, such as \"operation_failed\"."
    )]
    async fn selfie_sync_pull(&self, _: Parameters<NoParams>) -> Result<CallToolResult, McpError> {
        let stream = self.sync_service.pull().await;
        let result = event_collector::collect_events(stream).await;
        Ok(tool_result(result))
    }
}

#[tool_handler]
impl<S: ServiceSet> ServerHandler for SelfieServer<S> {
    // The one place every tool call passes through. The macro's own `call_tool`
    // is what this repeats, with two additions: the call runs on a copy of the
    // server whose services carry the request's token, which rmcp cancels when
    // the client sends `notifications/cancelled` or disconnects, and the call
    // holds a token on `in_flight` until it has finished.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let _in_flight = self.in_flight.token();
        let scoped = self.for_request(context.ct.clone());
        let call = rmcp::handler::server::tool::ToolCallContext::new(&scoped, request, context);
        Self::tool_router().call(call).await
    }

    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(ToolsCapability::default());
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("selfie-mcp", env!("CARGO_PKG_VERSION")))
    }
}

/// How long shutdown waits for canceled tool calls to stop their commands.
pub const SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Wait up to `limit` for every tool call counted by `in_flight` to finish.
///
/// Call it after the server has stopped. A call that rmcp canceled is still
/// ending its command, and a process that exits first leaves that command
/// running.
pub async fn wait_for_calls(in_flight: &TaskTracker, limit: std::time::Duration) {
    in_flight.close();
    if tokio::time::timeout(limit, in_flight.wait()).await.is_err() {
        tracing::warn!(
            calls = in_flight.len(),
            "tool calls were still stopping their commands when the server exited"
        );
    }
}

/// The MCP answer to a refused name check.
///
/// A conflict is about the name the caller sent, so it is `invalid_params`. Its
/// message states the fact and what the calling tool can do about it, and its
/// data lists every file claiming the name under `conflicting_paths`.
///
/// A package or dotfiles directory selfie could not read is not about the name,
/// so it comes back as a refusal in the shape the deploy and drift tools use:
/// `status` and `reason`, plus `package_directory` or `dotfiles_directory`
/// naming the directory.
// Reporting an unreadable directory as invalid input is what sends an agent round a
// loop of names that all fail identically.
fn namespace_refusal(
    error: selfie::namespace::NamespaceValidationError,
    check: NameCheck,
) -> Result<CallToolResult, McpError> {
    use selfie::namespace::NamespaceValidationError as Invalid;

    let (directory_key, listing) = match &error {
        Invalid::PackageDirectoryUnreadable(listing) => ("package_directory", listing),
        Invalid::DotfilesDirectoryUnreadable(listing) => ("dotfiles_directory", listing),
        Invalid::Conflict(conflict) => {
            use selfie::namespace::Remedy;

            let remedy = match (conflict.remedy(), check) {
                (Remedy::ChooseAnotherName, _) => "Choose a different name.",
                (Remedy::UseThePackage, NameCheck::SpecCreate) => {
                    "Use selfie_spec_update to change it, or choose a different name."
                }
                (Remedy::UseThePackage, NameCheck::DotfilesTrack) => {
                    "Give it as `package` instead to track a file for it, or choose a different \
                     name."
                }
                (Remedy::RemoveTheDotfileSpec, _) => "Remove it first or choose a different name.",
                (Remedy::FixOrRemoveTheFile, _) => {
                    "Fix or remove that file, or choose a different name."
                }
            };
            // The paths as a field, so an assistant need not parse them out of
            // the message.
            return Err(McpError::invalid_params(
                format!("{conflict} {remedy}"),
                Some(serde_json::json!({
                    "conflicting_paths": event_collector::paths_json(conflict.paths()),
                })),
            ));
        }
    };
    let mut result = serde_json::json!({
        "status": "refused",
        "reason": error.to_string(),
    });
    result[directory_key] = listing.path().display().to_string().into();
    let payload = serde_json::json!({ "result": result, "data": [] });
    Ok(CallToolResult::error(vec![ContentBlock::text(
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    )]))
}

/// The mode the `mode` and `no_mode` of a track ask for.
fn track_mode(mode: Option<&str>, no_mode: bool) -> Result<TrackMode, McpError> {
    let invalid = |message: String| McpError::invalid_params(message, None);
    match (mode, no_mode) {
        (Some(_), true) => Err(invalid(
            "`mode` and `no_mode` contradict each other. Give one of them.".to_string(),
        )),
        (Some(mode), false) => match mode.parse::<FileMode>() {
            Ok(mode) => Ok(TrackMode::Set(mode)),
            Err(e) => Err(invalid(format!("{e}. {}", e.suggestion()))),
        },
        (None, true) => Ok(TrackMode::Omit),
        (None, false) => Ok(TrackMode::Detect),
    }
}

/// Which tool's name check refused, for the remedy it offers.
#[derive(Clone, Copy)]
enum NameCheck {
    SpecCreate,
    DotfilesTrack,
}

fn tool_result(result: event_collector::EventCollectorResult) -> CallToolResult {
    let json = serde_json::to_string_pretty(&result.data).unwrap_or_default();
    if result.success {
        CallToolResult::success(vec![ContentBlock::text(json)])
    } else {
        CallToolResult::error(vec![ContentBlock::text(json)])
    }
}

/// A commit message given for one package.
struct GivenMessage {
    /// The package's name as the caller spelled it.
    name: String,
    message: String,
}

/// The messages a push was given, by package name with case folded, as a name
/// is looked up everywhere else.
type GivenMessages = BTreeMap<String, GivenMessage>;

/// The push `params` asks for, and the messages it gives for single packages.
///
/// # Errors
///
/// The refusal, naming the argument no commit could take a message from.
fn push_request(params: SyncPushParam) -> Result<(PushOptions, GivenMessages), String> {
    let mode = match (params.batch, params.message) {
        (false, None) => PushMode::PerPackage,
        (false, Some(_)) => {
            return Err(
                "`message` is used only when `batch` is true; for a commit per package, give \
                 each package's message in `messages`"
                    .to_string(),
            );
        }
        (true, _) if !params.messages.is_empty() => {
            return Err(
                "`messages` is not used when `batch` is true, which makes one commit; give its \
                 message in `message`"
                    .to_string(),
            );
        }
        // The library refuses a blank message too. Refusing here names the
        // argument.
        (true, Some(message)) if is_blank_message(&message) => {
            return Err(
                "`message` is blank; say what changed, or leave it out for a generated message"
                    .to_string(),
            );
        }
        (true, message) => PushMode::Batch { message },
    };
    let mut messages = GivenMessages::new();
    for (name, message) in params.messages {
        if is_blank_message(&message) {
            return Err(format!(
                "The message `messages` gives for '{name}' is blank; say what changed, or leave \
                 it out for a generated message"
            ));
        }
        let folded = name.to_lowercase();
        if let Some(twin) = messages.get(&folded) {
            return Err(format!(
                "`messages` names one package twice: '{}' and '{name}' differ only in case",
                twin.name
            ));
        }
        messages.insert(folded, GivenMessage { name, message });
    }
    let options = PushOptions {
        mode,
        include_ungrouped: params.include_ungrouped,
        push_waiting: params.push_waiting,
    };
    Ok((options, messages))
}

/// What a refusal says about the `ahead` commits made and not yet pushed, for
/// it to end with: that a call without `refused` pushes them. Empty for none.
fn waiting_commits(ahead: Option<usize>, refused: &str) -> String {
    match ahead {
        Some(0) => String::new(),
        Some(1) => {
            format!(". 1 commit is already made and waiting; a call without {refused} pushes it")
        }
        Some(n) => format!(
            ". {n} commits are already made and waiting; a call without {refused} pushes them"
        ),
        None => format!(
            ". Commits already made cannot be counted; a call without {refused} pushes any that \
             are waiting"
        ),
    }
}

/// Checks that each package `messages` names has a commit in `prepared`.
///
/// # Errors
///
/// The refusal, listing the names that match no commit and the ones that would,
/// and saying how to push any commits already made.
fn match_messages(messages: &GivenMessages, prepared: &PrepareResult) -> Result<(), String> {
    let pending = &prepared.pending_commits;
    let committing: BTreeSet<String> = pending.iter().map(|c| c.name.to_lowercase()).collect();
    let unmatched: Vec<String> = messages
        .iter()
        .filter(|(folded, _)| !committing.contains(*folded))
        .map(|(_, given)| format!("'{}'", given.name))
        .collect();
    if unmatched.is_empty() {
        return Ok(());
    }
    let available = if pending.is_empty() {
        "there is nothing to commit".to_string()
    } else {
        let names: Vec<&str> = pending.iter().map(|c| c.name.as_str()).collect();
        format!("the commits to make are for: {}", names.join(", "))
    };
    Err(format!(
        "`messages` names what this push has no commit for: {}; {available}{}",
        unmatched.join(", "),
        waiting_commits(prepared.ahead, "those names")
    ))
}

/// The error result of a push refused for the commit messages it was given.
fn refused_messages(refusal: &str, warnings: &[PushWarning]) -> CallToolResult {
    let mut data = serde_json::json!({
        "status": "error",
        "message": format!("{refusal}. Nothing was committed or pushed."),
    });
    // A warning can say why a name has no commit, such as files left out
    // because no package owns them.
    if !warnings.is_empty() {
        data["warnings"] = warning_texts(warnings, PushFate::Refused).into();
    }
    let left_out = left_out_rows(warnings);
    if !left_out.is_empty() {
        data["left_out"] = left_out.into();
    }
    CallToolResult::error(vec![ContentBlock::text(
        serde_json::to_string_pretty(&data).unwrap_or_default(),
    )])
}

fn warning_texts(warnings: &[PushWarning], fate: PushFate) -> Vec<String> {
    warnings
        .iter()
        .map(|warning| warning.sentence(fate).to_string())
        .collect()
}

/// One row for each reason `warnings` gives for leaving paths out, with the first of
/// the paths and how many there are.
fn left_out_rows(warnings: &[PushWarning]) -> Vec<serde_json::Value> {
    warnings
        .iter()
        .filter_map(|warning| match warning {
            PushWarning::LeftOut(left_out) => Some(serde_json::json!({
                "reason": <&str>::from(left_out.reason),
                "count": left_out.paths.len(),
                "paths": left_out
                    .shown()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>(),
            })),
            _ => None,
        })
        .collect()
}

/// Builds the error result of a push that could not prepare its commits.
fn push_error_json(error: &selfie::sync_service::SyncError) -> serde_json::Value {
    let mut data = serde_json::json!({
        "status": "error",
        "message": error.to_string(),
    });
    // Which file and field failed, so an assistant can fix them without parsing
    // the message.
    if let selfie::sync_service::SyncError::ValidationFailed { failures } = error {
        data["failures"] = event_collector::push_failures_json(failures).into();
    }
    // A git error here carries the `kind` a failed git step's result carries, so
    // an assistant reads one label set whichever phase of the push failed.
    if let Some(kind) = error.kind() {
        data["kind"] = kind.into();
    }
    data
}

#[cfg(test)]
mod argument_tests;

#[cfg(test)]
mod cancellation_tests;

#[cfg(test)]
mod output_tests;

#[cfg(test)]
mod sync_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{LiveServices, dotfiles_repository};
    use selfie::{
        commands::ShellCommandRunner,
        package::{
            SpecOrigin, repository::yaml::YamlPackageRepository, service::PackageServiceImpl,
        },
    };

    // The server selfie-mcp runs.
    pub(super) type LiveServer = SelfieServer<LiveServices>;

    // A push that fails before any git step names the label the same git error
    // has inside a failed step, so the two phases share one label set.
    #[test]
    fn a_push_error_names_its_git_label() {
        let rejected = push_error_json(&selfie::sync_service::SyncError::GitError(
            selfie::git::GitSyncError::PushRejected,
        ));
        assert_eq!(rejected["status"], "error");
        assert_eq!(rejected["kind"], "push_rejected");

        let outside = push_error_json(&selfie::sync_service::SyncError::NotARepo(
            selfie::sync_service::port::NotARepository { path: "/p".into() },
        ));
        assert_eq!(outside["kind"], "not_a_repo");
    }

    // A description that lists the labels of why a status is unknown, or why a
    // check gave no answer, lists every one the enums define, and places each
    // in the group its reason's coverage decides.
    #[test]
    fn the_status_descriptions_list_every_label() {
        use selfie::package::event::{CheckFailure, Coverage, RefusalKind, UnknownStatus};
        use selfie::package::port::LookupFailure;
        use strum::VariantNames;

        // UnknownStatus's own labels, one per variant that names one. The match
        // is exhaustive, so a variant added later fails the build here until its
        // label is gathered.
        let own: Vec<&str> = [
            UnknownStatus::Refused {
                kind: RefusalKind::NoEnvironments,
                reason: test_common::message(""),
            },
            UnknownStatus::NotInEnvironment,
            UnknownStatus::NoCheckCommand,
        ]
        .iter()
        .filter_map(|unknown| match unknown {
            UnknownStatus::Refused { .. }
            | UnknownStatus::NotInEnvironment
            | UnknownStatus::NoCheckCommand => unknown.kind(),
            // These take the carried failure's label, gathered from its enum
            // below, or have none.
            UnknownStatus::LookupFailed(_)
            | UnknownStatus::CheckFailed(_)
            | UnknownStatus::InstallerUnknown(_)
            | UnknownStatus::Error(_) => None,
        })
        .collect();
        // Only `package list` runs checks in tasks of their own, so only its
        // description offers an internal failure, a check task that panicked.
        let internal =
            CheckFailure::Internal(selfie::package::event::CheckFault::TaskPanicked).kind();
        let quoted = |description: &str, label: &str| description.contains(&format!("\"{label}\""));
        let description = |tool: rmcp::model::Tool| tool.description.unwrap_or_default();

        let status = description(LiveServer::package_status_tool_attr());
        for label in LookupFailure::VARIANTS.iter().chain(&own) {
            assert!(quoted(&status, label), "package_status omits {label}");
        }
        for (name, text) in [
            ("package_status", &status),
            (
                "package_check",
                &description(LiveServer::package_check_tool_attr()),
            ),
            (
                "package_list",
                &description(LiveServer::package_list_tool_attr()),
            ),
        ] {
            for label in CheckFailure::VARIANTS {
                let offered = *label != internal || name == "package_list";
                assert_eq!(quoted(text, label), offered, "{name} and {label}");
            }
        }

        let reasons = crate::test_samples::every_labeled_reason();
        let label = |reason: &UnknownStatus| reason.kind().expect("every sample has a label");
        let mut sampled: Vec<&str> = reasons.iter().map(label).collect();
        sampled.sort_unstable();
        let mut defined: Vec<&str> = LookupFailure::VARIANTS
            .iter()
            .chain(CheckFailure::VARIANTS)
            .copied()
            .chain(own.iter().copied())
            .collect();
        defined.sort_unstable();
        assert_eq!(sampled, defined, "one sample per label");
        let grouped = |reasons: &[UnknownStatus], text: &str, coverage: Coverage| {
            let mut labels: Vec<&'static str> = reasons
                .iter()
                .filter(|reason| reason.coverage() == coverage)
                .map(|reason| reason.kind().expect("every sample has a label"))
                .filter(|label| quoted(text, label))
                .collect();
            labels.sort_unstable();
            labels
        };

        // package_status names the answered labels, and every other labeled
        // row is unanswered. Only a row with no label is an error.
        let answered = labels_in(between(
            &status,
            "Every unknown row except ",
            " goes in `unanswered`",
        ));
        assert_eq!(answered, grouped(&reasons, &status, Coverage::Answered));
        assert_eq!(
            grouped(&reasons, &status, Coverage::Error),
            Vec::<&str>::new()
        );
        let unlabeled = UnknownStatus::Error(selfie::package::port::PackageRepoError::IoError(
            std::sync::Arc::new(std::io::Error::other("e")),
        ));
        assert_eq!(unlabeled.kind(), None);
        assert_eq!(unlabeled.coverage(), Coverage::Error);
        assert!(
            status.contains("(`kind` null) goes in `errors`"),
            "{status}"
        );

        // package_list names the error labels, and every other check with no
        // answer is unanswered.
        let list = description(LiveServer::package_list_tool_attr());
        let checks: Vec<UnknownStatus> = reasons
            .into_iter()
            .filter(|reason| matches!(reason, UnknownStatus::CheckFailed(_)))
            .collect();
        let errors = labels_in(between(&list, "`errors` holds", "."));
        assert!(
            list.contains(
                "no entry in this environment, listed under all_environments=true, has a null `status`, `kind` \
                 and `reason`"
            ),
            "{list}"
        );
        assert_eq!(errors, grouped(&checks, &list, Coverage::Error));
        assert_eq!(
            grouped(&checks, &list, Coverage::Answered),
            Vec::<&str>::new()
        );
    }

    // The text of `description` from the end of `from` to the start of the
    // next `to`.
    fn between<'a>(description: &'a str, from: &str, to: &str) -> &'a str {
        let start = description
            .find(from)
            .unwrap_or_else(|| panic!("no {from:?} in {description}"))
            + from.len();
        let length = description[start..]
            .find(to)
            .unwrap_or_else(|| panic!("no {to:?} after {from:?} in {description}"));
        &description[start..start + length]
    }

    // The labels quoted in `text`, sorted.
    fn labels_in(text: &str) -> Vec<&str> {
        let mut labels: Vec<&str> = text.split('"').skip(1).step_by(2).collect();
        labels.sort_unstable();
        labels
    }

    // The spec_create description lists exactly the refusal labels MCP can
    // produce. It builds every spec at `<package_directory>/<name>.yml`, so only a
    // bad name can be refused; the other two cannot arise from it.
    #[test]
    fn the_spec_create_description_lists_its_refusal_labels() {
        use selfie::package::event::Uncreatable;

        let description = LiveServer::spec_create_tool_attr()
            .description
            .unwrap_or_default();
        assert_eq!(
            labels_after(&description, "A name that breaks the spec-name rule"),
            [Uncreatable::InvalidName.kind()]
        );
    }

    // Both installed-by descriptions list exactly the labels an installed-by check that gave
    // no answer can take: every check failure's but `internal`, which only a check
    // task in `package list` can produce.
    #[test]
    fn the_installed_by_descriptions_list_every_failure_label() {
        use selfie::package::event::CheckFailure;
        use strum::VariantNames;

        let internal =
            CheckFailure::Internal(selfie::package::event::CheckFault::TaskPanicked).kind();
        let expected: Vec<&str> = CheckFailure::VARIANTS
            .iter()
            .copied()
            .filter(|label| *label != internal)
            .collect();
        for tool in [
            LiveServer::package_installed_by_tool_attr(),
            LiveServer::package_installed_by_all_tool_attr(),
        ] {
            let description = tool.description.unwrap_or_default();
            let mut listed = labels_after(&description, "`kind` is \"canceled\"");
            // The sentence names `working_directory_unusable` twice.
            listed.sort_unstable();
            listed.dedup();
            let mut expected = expected.clone();
            expected.sort_unstable();
            assert_eq!(listed, expected, "{}", tool.name);
        }
    }

    // Both install descriptions list every reason a package's dotfiles can be
    // left out for.
    #[test]
    fn the_install_descriptions_list_every_reason_for_leaving_a_package_out() {
        use selfie::package::event::NotDeployedReason;
        use strum::VariantNames;

        let mut expected = NotDeployedReason::VARIANTS.to_vec();
        expected.sort_unstable();
        for tool in [
            LiveServer::package_install_tool_attr(),
            LiveServer::package_install_all_tool_attr(),
        ] {
            let description = tool.description.unwrap_or_default();
            let reasons = between(&description, "with `reason`", "and `deploy_command`");
            assert_eq!(labels_in(reasons), expected, "{}", tool.name);
        }
    }

    // Every description that explains a skipped spec's `level` names the labels
    // the rows carry.
    #[test]
    fn the_descriptions_list_the_levels_of_a_skipped_spec() {
        use selfie::validation::ValidationLevel::{Error, Warning};

        let expected = [Error, Warning].map(<&str>::from);
        for tool in [
            LiveServer::spec_validate_all_tool_attr(),
            LiveServer::selfie_dotfiles_deploy_tool_attr(),
            LiveServer::selfie_dotfiles_list_tool_attr(),
            LiveServer::selfie_dotfiles_drift_tool_attr(),
        ] {
            let description = tool.description.unwrap_or_default();
            let levels = between(&description, "Its `level` is", "for a dotfiles spec");
            assert_eq!(labels_in(levels), expected, "{}", tool.name);
        }

        // These tools return the row at one level only, and it decides nothing
        // about the call.
        for (tool, level) in [
            (LiveServer::spec_remove_tool_attr(), Error),
            (LiveServer::spec_validate_tool_attr(), Warning),
            (LiveServer::spec_update_tool_attr(), Warning),
            (LiveServer::spec_update_batch_tool_attr(), Warning),
        ] {
            let description = tool.description.unwrap_or_default();
            let row = &description[description.rfind("`spec_skipped` row").unwrap()..];
            let level = <&str>::from(level);
            assert_eq!(
                labels_in(between(row, "`level`", "describes")),
                [level],
                "{}",
                tool.name
            );
            let subject = between(row, "describes ", ".");
            assert!(subject.contains(", not the "), "{}: {subject}", tool.name);
        }

        // An installed-by check leaves out what it could not load and is refused for it, and
        // a sync status refers to drift's description.
        let installed_by = LiveServer::package_installed_by_all_tool_attr()
            .description
            .unwrap();
        assert!(
            installed_by.contains("`spec_skipped` row with `level` \"error\""),
            "{installed_by}"
        );
        let status = LiveServer::selfie_sync_status_tool_attr()
            .description
            .unwrap();
        assert!(
            status.contains(
                "`spec_skipped` rows, with `level` as selfie_dotfiles_drift describes it"
            ),
            "{status}"
        );
    }

    // Every description that lists a refused row's `kind` values names every
    // value that tool's rows can carry, `ambiguous_name` included.
    #[test]
    fn the_refused_kind_lists_name_every_kind_the_rows_carry() {
        use selfie::package::event::RefusalKind;

        let every: Vec<String> = [
            RefusalKind::UnknownTopLevelKeys,
            RefusalKind::UnknownEnvironmentKeys,
            RefusalKind::UncheckedTopLevel,
            RefusalKind::NoEnvironments,
            RefusalKind::AmbiguousName,
        ]
        .into_iter()
        .map(|kind| <&str>::from(kind).to_string())
        .collect();
        for (tool, lead, expected) in [
            (LiveServer::spec_list_tool_attr(), "`refused` array", &every),
            (
                LiveServer::package_list_tool_attr(),
                "`refused` array",
                &every,
            ),
            (
                LiveServer::selfie_dotfiles_list_tool_attr(),
                "`refused` array",
                &every,
            ),
            (
                LiveServer::package_installed_by_all_tool_attr(),
                "`package_refused` row per package",
                &every,
            ),
        ] {
            let description = tool.description.unwrap_or_default();
            let mut listed = labels_after(&description, lead);
            listed.sort_unstable();
            let mut expected = expected.clone();
            expected.sort_unstable();
            assert_eq!(listed, expected, "{}", tool.name);
        }
    }

    // The quoted labels in the sentence of `description` that starts at `lead`.
    fn labels_after(description: &str, lead: &str) -> Vec<String> {
        let start = description
            .find(lead)
            .unwrap_or_else(|| panic!("no {lead:?} in {description}"));
        let sentence = description[start..].split(". ").next().unwrap_or_default();
        sentence
            .split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }

    // A description that lists the issue categories lists exactly the labels the
    // server emits.
    #[test]
    fn the_descriptions_list_the_category_labels_the_server_emits() {
        use selfie::sync_service::PushIssueCategory;
        use selfie::validation::ValidationErrorCategory as Category;

        let all = [
            Category::RequiredField,
            Category::InvalidValue,
            Category::Environment,
            Category::CommandSyntax,
            Category::UrlFormat,
            Category::PathFormat,
            Category::Dependency,
            Category::Advisory,
        ];
        // Exhaustive, so a category added later fails the build until it is
        // listed above.
        for category in all {
            match category {
                Category::RequiredField
                | Category::InvalidValue
                | Category::Environment
                | Category::CommandSyntax
                | Category::UrlFormat
                | Category::PathFormat
                | Category::Dependency
                | Category::Advisory => {}
            }
        }
        let emitted: Vec<String> = all
            .into_iter()
            .map(|c| event_collector::validation_category_label(c).to_string())
            .collect();

        // Create does not resolve the dependency graph, so its list leaves that
        // category out.
        let dependency = event_collector::validation_category_label(Category::Dependency);
        let without_dependency: Vec<String> = emitted
            .iter()
            .filter(|label| *label != dependency)
            .cloned()
            .collect();
        for (tool, expected) in [
            (LiveServer::spec_validate_tool_attr(), &emitted),
            (LiveServer::spec_validate_all_tool_attr(), &emitted),
            (LiveServer::spec_create_tool_attr(), &without_dependency),
        ] {
            let description = tool.description.unwrap_or_default();
            assert_eq!(
                &labels_after(&description, "An issue's `category` is"),
                expected,
                "{}",
                tool.name
            );
        }

        let push_kinds = [
            PushIssueCategory::NameCollision,
            PushIssueCategory::FileError,
            PushIssueCategory::ParseError,
            PushIssueCategory::DeployRefusal,
        ];
        for category in push_kinds {
            match category {
                PushIssueCategory::Validation(_)
                | PushIssueCategory::NameCollision
                | PushIssueCategory::FileError
                | PushIssueCategory::ParseError
                | PushIssueCategory::DeployRefusal => {}
            }
        }
        let push_only: Vec<String> = push_kinds
            .into_iter()
            .map(|c| event_collector::push_category_label(c).to_string())
            .collect();
        let push = LiveServer::selfie_sync_push_tool_attr()
            .description
            .unwrap_or_default();
        assert_eq!(labels_after(&push, "Its `category` is"), push_only);
    }

    // A push the validator stopped carries each failing file as fields.
    #[test]
    fn a_push_stopped_by_validation_carries_its_failures() {
        use selfie::sync_service::{
            PackageValidationFailure, PackageValidationIssue, PushIssueCategory, SyncError,
        };

        let error = SyncError::ValidationFailed {
            failures: vec![PackageValidationFailure {
                path: "packages/bat.yml".into(),
                issues: vec![PackageValidationIssue {
                    level: selfie::validation::ValidationLevel::Error,
                    category: PushIssueCategory::ParseError,
                    field: "-".to_string(),
                    message: "unclosed bracket".into(),
                    location: None,
                    suggestion: None,
                }],
            }],
        };

        let data = push_error_json(&error);

        assert_eq!(data["status"], "error");
        assert_eq!(data["failures"][0]["path"], "packages/bat.yml");
        assert_eq!(data["failures"][0]["issues"][0]["category"], "parse_error");
    }

    // A taken name reaches an assistant as the fact and the remedy for its tool.
    #[test]
    fn a_name_conflict_is_the_taken_name_sentence() {
        let error = selfie::namespace::NamespaceValidationError::Conflict(
            selfie::namespace::NamespaceConflict::new(
                "rc",
                selfie::namespace::NameLocation::Dotfiles,
                vec!["/d/rc.yml".into()],
                || selfie::namespace::ClaimantKind::Spec,
            )
            .expect("one claimant"),
        );

        let Err(refusal) = namespace_refusal(error, NameCheck::DotfilesTrack) else {
            panic!("a conflict is an error");
        };

        assert_eq!(
            refusal.message,
            "A dotfile spec named 'rc' already exists (/d/rc.yml). Remove it first or choose a \
             different name."
        );
    }

    // A name several files claim gets one remedy whichever tool asked: the
    // sentence already says the extra files must go, and the tools a single
    // claimant's remedy points at refuse the name until they do.
    #[test]
    fn a_name_several_specs_claim_gets_one_remedy_for_every_tool() {
        use selfie::namespace::NameLocation;

        for found_in in [NameLocation::Packages, NameLocation::Dotfiles] {
            for check in [NameCheck::SpecCreate, NameCheck::DotfilesTrack] {
                let conflict = selfie::namespace::NamespaceConflict::new(
                    "dup",
                    found_in.clone(),
                    vec!["/s/dup.yaml".into(), "/s/dup.yml".into()],
                    || selfie::namespace::ClaimantKind::Spec,
                )
                .expect("two claimants");
                let Err(refusal) = namespace_refusal(conflict.into(), check) else {
                    panic!("a conflict is an error");
                };

                assert!(
                    refusal
                        .message
                        .ends_with("all but one must be removed. Choose a different name."),
                    "{}",
                    refusal.message
                );
                for wrong in ["Remove it", "selfie_spec_update", "`package`"] {
                    assert!(!refusal.message.contains(wrong), "{}", refusal.message);
                }
            }
        }
    }

    // No tool can use a spec that does not load, so each one's refusal names the
    // file to fix and offers no other tool.
    #[test]
    fn a_name_an_unloadable_spec_claims_says_to_fix_the_file() {
        use selfie::namespace::{ClaimantKind, NameLocation, NamespaceConflict};

        for found_in in [NameLocation::Packages, NameLocation::Dotfiles] {
            for check in [NameCheck::SpecCreate, NameCheck::DotfilesTrack] {
                let conflict = NamespaceConflict::new(
                    "bad",
                    found_in.clone(),
                    vec!["/s/bad.yml".into()],
                    || ClaimantKind::Unloadable,
                )
                .expect("one claimant");
                let Err(refusal) = namespace_refusal(conflict.into(), check) else {
                    panic!("a conflict is an error");
                };

                assert!(
                    refusal.message.ends_with(
                        "could not be loaded (/s/bad.yml). Fix or remove that file, or choose a \
                         different name."
                    ),
                    "{}",
                    refusal.message
                );
            }
        }
    }

    // A taken name carries every file claiming it as data, in lookup order, so
    // a path holding the ", " the message joins them with cannot blur the list.
    #[test]
    fn a_name_conflict_carries_its_claimants_as_data() {
        let paths = ["/s/a, b/dup.yaml", "/s/dup.yml"];
        for check in [NameCheck::SpecCreate, NameCheck::DotfilesTrack] {
            let conflict = selfie::namespace::NamespaceConflict::new(
                "dup",
                selfie::namespace::NameLocation::Packages,
                paths.iter().map(std::path::PathBuf::from).collect(),
                || selfie::namespace::ClaimantKind::Spec,
            )
            .expect("two claimants");
            let Err(refusal) = namespace_refusal(conflict.into(), check) else {
                panic!("a conflict is an error");
            };

            assert_eq!(
                refusal.data,
                Some(serde_json::json!({ "conflicting_paths": paths })),
                "{refusal:?}"
            );
        }
    }

    // A create over a taken name names the file that holds it.
    #[tokio::test]
    async fn spec_create_names_the_file_that_holds_the_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_spec(&packages, "bat", "test");
        let server = server_over(&packages, None);
        let params: CreateParam = serde_json::from_value(serde_json::json!({
            "package": "bat",
            "install": "true",
            "environment": "test",
        }))
        .unwrap();

        let Err(refusal) = server.spec_create(Parameters(params)).await else {
            panic!("a taken name is refused");
        };

        let data = refusal.data.expect("the refusal carries data");
        let claimant = packages.join("bat.yml").display().to_string();
        assert_eq!(data["conflicting_paths"], serde_json::json!([claimant]));
    }

    // A track under a package's name names the file that holds it, with the
    // remedy a track has, and copies nothing.
    #[tokio::test]
    async fn dotfiles_track_names_the_file_that_holds_the_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        write_spec(&packages, "bat", "test");
        let file = temp.path().join("batrc");
        std::fs::write(&file, "a\n").unwrap();
        let server = server_over(&packages, Some(&dotfiles));

        let Err(refusal) = server
            .selfie_dotfiles_track(Parameters(TrackDotfileParam {
                package: None,
                name: Some("bat".to_string()),
                file: file.display().to_string(),
                mode: None,
                no_mode: false,
            }))
            .await
        else {
            panic!("a taken name is refused");
        };

        let claimant = packages.join("bat.yml").display().to_string();
        assert_eq!(
            refusal.message,
            format!(
                "'bat' is already a package ({claimant}). Give it as `package` instead to \
                 track a file for it, or choose a different name."
            )
        );
        assert_eq!(
            refusal.data,
            Some(serde_json::json!({ "conflicting_paths": [claimant] }))
        );
        assert_eq!(std::fs::read_dir(&dotfiles).unwrap().count(), 0);
    }

    // A package's name gets the remedy for the tool that asked: an update for
    // a create, the track's other parameter for a track.
    #[test]
    fn a_package_name_conflict_offers_the_calling_tools_remedy() {
        let conflict = || {
            selfie::namespace::NamespaceValidationError::Conflict(
                selfie::namespace::NamespaceConflict::new(
                    "bat",
                    selfie::namespace::NameLocation::Packages,
                    vec!["/p/bat.yml".into()],
                    || selfie::namespace::ClaimantKind::Spec,
                )
                .expect("one claimant"),
            )
        };

        let Err(create) = namespace_refusal(conflict(), NameCheck::SpecCreate) else {
            panic!("a conflict is an error");
        };
        let Err(track) = namespace_refusal(conflict(), NameCheck::DotfilesTrack) else {
            panic!("a conflict is an error");
        };

        assert!(
            create
                .message
                .starts_with("'bat' is already a package (/p/bat.yml).")
        );
        assert!(create.message.contains("selfie_spec_update"), "{create:?}");
        assert!(track.message.contains("Give it as `package`"), "{track:?}");
    }

    // auto_accept answers a conflict and never authorizes writing through a
    // repository file's symlinked target, so neither text an assistant reads
    // about it may promise an overwrite without naming that refusal.
    #[test]
    fn the_auto_accept_promise_names_the_symlink_exception() {
        let tool = LiveServer::selfie_dotfiles_deploy_tool_attr();
        // The field's doc comment keeps its line breaks in the schema.
        let field = tool.input_schema["properties"]["auto_accept"]["description"]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!field.contains("force overwrite"), "{field}");
        assert!(
            field.contains("A repository-file entry whose target is a symlink is refused"),
            "{field}"
        );

        let description = tool.description.unwrap_or_default();
        let promise = between(&description, "unless you pass auto_accept=true", ".");
        assert!(promise.contains("symlinked target"), "{promise:?}");
    }

    // A dotfiles directory that is there and cannot be listed fails the listing,
    // after a warning row naming it, and the description says so.
    #[tokio::test]
    async fn dotfiles_list_fails_on_a_dotfiles_directory_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;

        // Checked first, so a run that skips the behavior below still checks
        // the promise.
        let description = LiveServer::selfie_dotfiles_list_tool_attr()
            .description
            .unwrap_or_default();
        assert!(
            description.contains(
                "A dotfiles directory that is there and cannot be read, or whose path cannot be \
                 classified at all, fails the call"
            ),
            "{description}"
        );

        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(dotfiles.join("rc.yml"), "name: rc\n").unwrap();
        // Restores the mode on drop, before `temp` is removed, so a failed
        // assertion cannot leave the temp dir unremovable.
        struct Restore<'a>(&'a std::path::Path);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        std::fs::set_permissions(&dotfiles, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore(&dotfiles);
        if std::fs::read_dir(&dotfiles).is_ok() {
            eprintln!("skipped: this user can list a mode-0 directory");
            return;
        }
        let server = server_over(&packages, Some(&dotfiles));

        let result = server.selfie_dotfiles_list(every_spec()).await.unwrap();

        let json = tool_json(&result);
        assert_eq!(result.is_error, Some(true), "got {json}");
        assert_eq!(json["result"]["status"], "failure", "got {json}");
        let warnings = event_collector::warning_rows(&json);
        assert_eq!(warnings.len(), 1, "got {json}");
        assert!(
            warnings[0]
                .to_string()
                .contains(&dotfiles.display().to_string()),
            "got {json}"
        );
    }

    #[test]
    fn deploy_param_defaults_auto_accept_to_false() {
        // Data-loss guard (selfie-45h): the MCP deploy path has no interactive
        // prompt, so an omitted `auto_accept` must deserialize to `false` — a
        // conflicting target (exists, untracked, different content) is then
        // skipped and reported with a diff rather than silently overwritten.
        // Overwriting must require an explicit `auto_accept: true`.
        let params: DeployParam =
            serde_json::from_str("{}").expect("empty params object should deserialize");
        assert!(
            !params.auto_accept,
            "auto_accept must default to false to prevent silent overwrites of divergent configs"
        );
    }

    // Parses a fixture rather than building one: a *malformed* entry cannot be
    // constructed programmatically — `DotfileEntry::new` only produces valid
    // ones — so testing how a refused entry is reported means parsing YAML, as
    // the repository does.
    fn entry(yaml: &str) -> selfie::package::DotfileEntry {
        selfie::yaml::parse(yaml).expect("fixture must parse")
    }

    #[test]
    fn a_refused_entry_is_reported_as_invalid_with_the_reason() {
        // `content_source()` returns a `Result`, and this is the consumer where a
        // silent drop is least visible: an assistant that never sees the entry
        // cannot tell the user why their dotfile does not deploy. It has to be
        // listed, and the reason has to name the offending var or key rather than
        // reciting every way an entry can be malformed.
        for (yaml, needle) in [
            (
                "source: creds.tpl\ntarget: ~/.creds\nvars:\n  not-a-name: op read x\n",
                "not-a-name",
            ),
            (
                "source: creds.tpl\ntarget: ~/.creds\n_vars:\n  api_key: op read x\n",
                "_vars",
            ),
            (
                "source: a.tpl\ncommand: op read x\ntarget: ~/.creds\n",
                "exactly one of",
            ),
            (
                "source: a.conf\ntarget: ~/.creds\nmode: 0600\n",
                "in quotes",
            ),
        ] {
            let json = crate::event_collector::dotfile_entry_json("creds", None, &entry(yaml));

            assert_eq!(json["kind"], "invalid", "for {yaml}");
            assert_eq!(json["target"], "~/.creds", "for {yaml}");
            assert!(
                json["error"].as_str().unwrap().contains(needle),
                "the reason must name what is wrong, got: {}",
                json["error"]
            );
        }
    }

    #[test]
    fn a_deployable_entry_is_still_described_by_its_source() {
        // The control: without it the test above could pass on a change that
        // reported every entry as invalid.
        let json = crate::event_collector::dotfile_entry_json(
            "creds",
            Some("macos"),
            &entry("source: creds.tpl\ntarget: ~/.creds\nvars:\n  api_key: op read x\n"),
        );

        assert_eq!(json["kind"], "template");
        assert_eq!(json["source"], "creds.tpl");
        assert_eq!(json["vars"][0], "api_key");
        assert_eq!(json["mode"], serde_json::Value::Null);
        assert!(json.get("error").is_none());

        let json = crate::event_collector::dotfile_entry_json(
            "npm",
            None,
            &entry("source: npmrc\ntarget: ~/.npmrc\nmode: \"600\"\n"),
        );
        assert_eq!(json["mode"], "0600");
    }

    // A server over `packages` and the given `dotfiles_directory`, or the
    // sibling default when `None`. Listing runs no command, so the login-shell
    // runner is never used.
    fn server_over(packages: &std::path::Path, dotfiles: Option<&std::path::Path>) -> LiveServer {
        server_with(packages, dotfiles, None)
    }

    // As `server_over`, with a configured `state_directory` as well.
    pub(super) fn server_with(
        packages: &std::path::Path,
        dotfiles: Option<&std::path::Path>,
        state: Option<&std::path::Path>,
    ) -> LiveServer {
        server_running(packages, dotfiles, state, |config| {
            ShellCommandRunner::login_shell(config.command_timeout())
        })
    }

    // As `server_with`, with the runner the package service runs commands on,
    // built from the configuration.
    pub(super) fn server_running(
        packages: &std::path::Path,
        dotfiles: Option<&std::path::Path>,
        state: Option<&std::path::Path>,
        runner: impl FnOnce(&SelfieConfig) -> ShellCommandRunner,
    ) -> LiveServer {
        server_wrapping(packages, dotfiles, state, runner, |live| live)
    }

    // As `server_running`, over the service set `wrap` makes of the live one.
    pub(super) fn server_wrapping<S: ServiceSet>(
        packages: &std::path::Path,
        dotfiles: Option<&std::path::Path>,
        state: Option<&std::path::Path>,
        runner: impl FnOnce(&SelfieConfig) -> ShellCommandRunner,
        wrap: impl FnOnce(LiveServices) -> S,
    ) -> SelfieServer<S> {
        let mut builder = selfie::config::SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(packages);
        if let Some(dotfiles) = dotfiles {
            builder = builder.dotfiles_directory(dotfiles.to_path_buf());
        }
        if let Some(state) = state {
            builder = builder.state_directory(state.to_path_buf());
        }
        server_configured(&builder.build(), runner, wrap)
    }

    // As `server_wrapping`, over a configuration the caller built.
    pub(super) fn server_configured<S: ServiceSet>(
        config: &SelfieConfig,
        runner: impl FnOnce(&SelfieConfig) -> ShellCommandRunner,
        wrap: impl FnOnce(LiveServices) -> S,
    ) -> SelfieServer<S> {
        let config = config.clone();
        let repo = YamlPackageRepository::new(
            RealFileSystem,
            config.package_directory().to_path_buf(),
            SpecOrigin::PackageDirectory,
        );
        let runner = runner(&config);
        let service = PackageServiceImpl::new(
            repo,
            dotfiles_repository(&config),
            runner.clone(),
            test_common::isolated_git_adapter(),
            config.clone(),
            CancellationToken::new(),
        );
        let services = LiveServices::new(
            service,
            &config,
            runner,
            test_common::isolated_git_adapter(),
        );
        SelfieServer::new(wrap(services), Vec::new())
    }

    // `selfie_spec_create` for `name`, with an inert install command.
    async fn create(server: &LiveServer, name: &str) -> serde_json::Value {
        let params: CreateParam = serde_json::from_value(serde_json::json!({
            "package": name,
            "install": "true",
            "environment": "test",
        }))
        .unwrap();
        tool_json(&server.spec_create(Parameters(params)).await.unwrap())
    }

    // The name rule is the library's, so the tool refuses what the loader would
    // refuse, a path that climbs out included, and admits what it would load.
    #[tokio::test]
    async fn spec_create_follows_the_spec_name_rule() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let server = server_over(&packages, None);

        // A file really is there outside the package directory, so a lookup
        // would answer "already taken"; the name rule must answer first.
        let outside = temp.path().join("outside.yml");
        std::fs::write(&outside, "keep").unwrap();

        for name in ["my tool", "../outside", ".hidden"] {
            let json = create(&server, name).await;
            assert!(
                json.to_string().contains("not a valid spec name"),
                "{name}: got {json}"
            );
            assert!(
                !json.to_string().contains("already taken"),
                "{name}: got {json}"
            );
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(std::fs::read_dir(&packages).unwrap().count(), 0);

        let json = create(&server, "node@20").await;
        assert!(
            packages.join("node@20.yml").exists(),
            "a legal name must be created: {json}"
        );
    }

    // The first package on a fresh machine: the package directory is not there
    // yet, holds no names, and the save creates it.
    #[tokio::test]
    async fn spec_create_writes_the_first_package_before_the_package_directory_exists() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let server = server_over(&packages, None);

        let json = create(&server, "brandnew").await;

        assert!(
            packages.join("brandnew.yml").is_file(),
            "the first package must be written: {json}"
        );
    }

    // The remove tool deletes a spec nobody changed, through the library path that
    // refuses a changed one.
    #[tokio::test]
    async fn spec_remove_deletes_an_unchanged_spec() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let server = server_over(&packages, None);
        create(&server, "gone").await;
        assert!(
            packages.join("gone.yml").is_file(),
            "control: the spec was created"
        );

        let params = RemoveParam {
            package: "gone".to_string(),
        };
        let json = tool_json(&server.spec_remove(Parameters(params)).await.unwrap());

        assert_eq!(json["result"]["status"], "success", "{json}");
        assert!(!packages.join("gone.yml").exists(), "{json}");
    }

    // A file at the package directory's path says nothing about the name, so the
    // tool refuses with the directory rather than calling the name invalid.
    #[tokio::test]
    async fn spec_create_refuses_when_the_package_directory_is_a_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::write(&packages, "not a directory").unwrap();
        let server = server_over(&packages, None);

        let json = create(&server, "brandnew").await;

        assert_eq!(json["result"]["status"], "refused", "got {json}");
        assert_eq!(
            json["result"]["package_directory"],
            packages.display().to_string(),
            "got {json}"
        );
        let reason = json["result"]["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("is not a directory, it is a regular file"),
            "got {json}"
        );
        assert_eq!(
            std::fs::read_to_string(&packages).unwrap(),
            "not a directory"
        );
    }

    // A package spec that declares no environment is refused here, as in every
    // environment, and nothing is reported for another one.
    #[tokio::test]
    async fn spec_info_refuses_a_package_spec_that_declares_no_environment() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(packages.join("noenv.yml"), "name: noenv\ndescription: x\n").unwrap();
        let server = server_over(&packages, None);
        let params = PackageNameParam {
            package: "noenv".to_string(),
        };

        let json = tool_json(&server.spec_info(Parameters(params)).await.unwrap());

        let info = &json["data"][0];
        assert_eq!(info["type"], "package_info", "{json}");
        assert!(
            info["refusal"].as_str().is_some_and(
                |reason| reason.starts_with("At least one environment must be defined")
            ),
            "{json}"
        );
        assert_eq!(info["refusal_elsewhere"], serde_json::Value::Null, "{json}");
        assert_eq!(info["environments"], serde_json::json!([]), "{json}");
    }

    // A spec `spec validate` would report an error for is not written, and the
    // failure carries each issue as fields.
    #[tokio::test]
    async fn spec_create_refuses_a_spec_that_would_not_validate() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let server = server_over(&packages, None);
        let params: CreateParam = serde_json::from_value(serde_json::json!({
            "package": "broken",
            "install": "true",
            "environment": "test",
            "homepage": "not a url",
        }))
        .unwrap();

        let json = tool_json(&server.spec_create(Parameters(params)).await.unwrap());

        assert!(!packages.join("broken.yml").exists(), "got {json}");
        let issues = json["result"]["issues"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            issues
                .iter()
                .any(|issue| issue["field"] == "homepage" && issue["level"] == "error"),
            "got {json}"
        );
    }

    // An install command the caller gave that is blank is refused, and nothing is
    // written, though validation alone only warns about one.
    #[tokio::test]
    async fn spec_create_refuses_a_blank_install_it_was_given() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let server = server_over(&packages, None);
        for install in ["# TODO", "\u{115f}\u{200b}"] {
            let params: CreateParam = serde_json::from_value(serde_json::json!({
                "package": "blank",
                "install": install,
                "environment": "test",
            }))
            .unwrap();

            let json = tool_json(&server.spec_create(Parameters(params)).await.unwrap());

            assert!(!packages.join("blank.yml").exists(), "got {json}");
            assert_eq!(json["result"]["status"], "failure", "got {json}");
            assert!(
                json["result"]["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("blank")),
                "got {json}"
            );
        }
    }

    // A command that does not parse as POSIX sh may run in the user's own shell, so
    // it is written and reported as a warning, never refused.
    #[tokio::test]
    async fn spec_create_writes_a_command_that_is_not_posix_sh() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let server = server_over(&packages, None);
        let params: CreateParam = serde_json::from_value(serde_json::json!({
            "package": "fishy",
            "install": r"echo 'it\'s fish'",
            "environment": "test",
        }))
        .unwrap();

        let json = tool_json(&server.spec_create(Parameters(params)).await.unwrap());

        assert_eq!(json["result"]["status"], "success", "got {json}");
        assert!(packages.join("fishy.yml").is_file(), "got {json}");
        assert!(
            json.to_string().contains("does not parse as POSIX sh"),
            "got {json}"
        );
    }

    // The parameter is `all_environments`, and `all` is refused by name.
    #[test]
    fn package_list_takes_all_environments_and_not_all() {
        let parse = |value| serde_json::from_value::<ListParam>(value);

        let every = parse(serde_json::json!({ "all_environments": true })).unwrap();
        assert!(every.all_environments);
        let refused = parse(serde_json::json!({ "all": true }))
            .err()
            .expect("`all` is not a parameter");
        assert!(refused.to_string().contains("`all`"), "{refused}");
    }

    // `not_installed` lists the packages that are not installed, and the summary
    // still counts the ones left out.
    #[tokio::test]
    async fn package_list_not_installed_leaves_out_the_rest_and_counts_them() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        for (name, check) in [
            ("absent", "    check: 'false'\n"),
            ("present", "    check: 'true'\n"),
            ("unchecked", ""),
        ] {
            std::fs::write(
                packages.join(format!("{name}.yml")),
                format!("name: {name}\nenvironments:\n  test:\n    install: 'true'\n{check}"),
            )
            .unwrap();
        }
        let server = server_over(&packages, None);
        let params: ListParam =
            serde_json::from_value(serde_json::json!({ "not_installed": true })).unwrap();

        let json = tool_json(&server.package_list(Parameters(params)).await.unwrap());

        let rows = json["data"].as_array().unwrap();
        let names: Vec<_> = rows
            .iter()
            .filter(|row| row["type"] == "package_list_item")
            .map(|row| row["name"].clone())
            .collect();
        assert_eq!(
            serde_json::json!(names),
            serde_json::json!(["absent"]),
            "{json}"
        );
        let summary = rows
            .iter()
            .find(|row| row["type"] == "package_list_summary")
            .unwrap();
        assert_eq!(summary["total_packages"], 3, "{json}");
        assert_eq!(summary["not_installed_count"], 1, "{json}");
        assert_eq!(summary["no_check_count"], 1, "{json}");
    }

    // The CLI refuses its two flags together, and so does the tool.
    #[tokio::test]
    async fn package_list_refuses_not_installed_with_all_environments() {
        let temp = tempfile::TempDir::new().unwrap();
        let server = server_over(temp.path(), None);
        let params: ListParam = serde_json::from_value(
            serde_json::json!({ "not_installed": true, "all_environments": true }),
        )
        .unwrap();

        let refused = server.package_list(Parameters(params)).await.unwrap_err();

        assert_eq!(refused.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(refused.message.contains("`not_installed`"), "{refused:?}");
        assert!(
            refused.message.contains("`all_environments`"),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn package_list_refuses_conflicts_with_either_other_scope() {
        let temp = tempfile::TempDir::new().unwrap();
        let server = server_over(temp.path(), None);
        for other in ["not_installed", "all_environments"] {
            let params: ListParam =
                serde_json::from_value(serde_json::json!({ "conflicts": true, other: true }))
                    .unwrap();

            let refused = server.package_list(Parameters(params)).await.unwrap_err();

            assert_eq!(refused.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(refused.message.contains("`conflicts`"), "{refused:?}");
        }
    }

    // A warning does not stop the create: the spec is written and the warning is
    // reported with it.
    #[tokio::test]
    async fn spec_create_reports_a_warning_and_still_writes() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let server = server_over(&packages, None);
        // An open quote draws a warning.
        let params: CreateParam = serde_json::from_value(serde_json::json!({
            "package": "elsewhere",
            "install": "echo 'open",
            "environment": "test",
        }))
        .unwrap();

        let json = tool_json(&server.spec_create(Parameters(params)).await.unwrap());

        assert!(packages.join("elsewhere.yml").is_file(), "got {json}");
        assert!(
            event_collector::validation_result_rows(&json)
                .iter()
                .any(|entry| entry["issues"].as_array().is_some_and(|issues| {
                    issues.iter().any(|issue| {
                        issue["level"] == "warning"
                            && issue["message"]
                                .as_str()
                                .is_some_and(|m| m.contains("does not parse as POSIX sh"))
                    })
                })),
            "got {json}"
        );
    }

    // Write the spec `name`, which configures `environment` only, into `packages`.
    fn write_spec(packages: &std::path::Path, name: &str, environment: &str) {
        std::fs::write(
            packages.join(format!("{name}.yml")),
            format!("name: {name}\nenvironments:\n  {environment}:\n    install: \"true\"\n"),
        )
        .unwrap();
    }

    // A spec whose homepage is not http, which draws a warning.
    fn write_spec_with_a_warning(packages: &std::path::Path, name: &str) {
        std::fs::write(
            packages.join(format!("{name}.yml")),
            format!(
                "name: {name}\nhomepage: \"ftp://example.com\"\nenvironments:\n  test:\n    \
                 install: \"true\"\n"
            ),
        )
        .unwrap();
    }

    fn update_description(package: &str) -> UpdateParam {
        serde_json::from_value(serde_json::json!({
            "package": package,
            "description": "A new description",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn spec_validate_reports_a_target_another_spec_deploys() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        for name in ["alpha", "beta"] {
            std::fs::write(
                packages.join(format!("{name}.yml")),
                format!(
                    "name: {name}\nenvironments:\n  test:\n    install: \"true\"\n    dotfiles:\n      \
                     - command: echo {name}\n        target: ~/.shared\n"
                ),
            )
            .unwrap();
        }
        let server = server_over(&packages, None);
        let params: PackageNameParam =
            serde_json::from_value(serde_json::json!({ "package": "alpha" })).unwrap();

        let result = server.spec_validate(Parameters(params)).await.unwrap();
        let json = tool_json(&result);

        assert_eq!(json["result"]["outcome"], "failed", "got {json}");
        let rows = event_collector::validation_result_rows(&json);
        assert_eq!(rows.len(), 1, "got {json}");
        assert_eq!(rows[0]["package"], "alpha", "got {json}");
        let messages = rows[0]["issues"].to_string();
        assert!(
            messages.contains("package 'alpha'") && messages.contains("package 'beta'"),
            "got {json}"
        );
    }

    // A dotfiles spec behind a package spec that does not parse has a row of its
    // own, whose `path` tells the two files by one name apart.
    #[tokio::test]
    async fn a_spec_behind_an_unparsable_one_has_a_row_with_its_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(packages.join("rc.yml"), "name: [unclosed\n").unwrap();
        // Named by its file, which is the name the package spec claims.
        std::fs::write(dotfiles.join("rc.yml"), "name: other\n").unwrap();
        let server = server_over(&packages, Some(&dotfiles));
        let params: PackageNameParam =
            serde_json::from_value(serde_json::json!({ "package": "rc" })).unwrap();

        let one = server.spec_validate(Parameters(params)).await.unwrap();
        let all = server.spec_validate_all(no_params()).await.unwrap();

        let path = dotfiles.join("rc.yml").display().to_string();
        for result in [one, all] {
            let json = tool_json(&result);
            assert_eq!(result.is_error, Some(true), "got {json}");
            let rows = event_collector::validation_result_rows(&json);
            assert_eq!(rows.len(), 1, "got {json}");
            assert_eq!(rows[0]["package"], "rc", "got {json}");
            assert_eq!(rows[0]["path"], path, "got {json}");
            assert_eq!(rows[0]["outcome"], "found", "got {json}");
        }
    }

    // A dotfiles spec that does not load either has a `spec_skipped` row from both
    // tools, at the level of a file selfie would not use.
    #[tokio::test]
    async fn an_unparsable_spec_behind_an_unparsable_one_has_a_skipped_row() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        for dir in [&packages, &dotfiles] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("rc.yml"), "name: [unclosed\n").unwrap();
        }
        let server = server_over(&packages, Some(&dotfiles));
        let params: PackageNameParam =
            serde_json::from_value(serde_json::json!({ "package": "rc" })).unwrap();

        let one = server.spec_validate(Parameters(params)).await.unwrap();
        let all = server.spec_validate_all(no_params()).await.unwrap();

        let path = dotfiles.join("rc.yml").display().to_string();
        for result in [one, all] {
            let json = tool_json(&result);
            assert_eq!(result.is_error, Some(true), "got {json}");
            let row = json["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["type"] == "spec_skipped" && row["path"] == path)
                .unwrap_or_else(|| panic!("no row for {path}: {json}"));
            assert_eq!(row["level"], "warning", "got {json}");
            assert_eq!(row["kind"], "yaml", "got {json}");
        }
    }

    #[tokio::test]
    async fn spec_update_reports_a_warning_and_still_writes() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_spec_with_a_warning(&packages, "elsewhere");
        let server = server_over(&packages, None);

        let json = tool_json(
            &server
                .spec_update(Parameters(update_description("elsewhere")))
                .await
                .unwrap(),
        );

        let written = std::fs::read_to_string(packages.join("elsewhere.yml")).unwrap();
        assert!(written.contains("A new description"), "got {json}");
        let rows = event_collector::validation_result_rows(&json);
        assert_eq!(rows.len(), 1, "got {json}");
        assert_eq!(rows[0]["outcome"], "found", "got {json}");
        assert!(
            rows[0]["issues"]
                .as_array()
                .is_some_and(
                    |issues| issues.iter().any(|issue| issue["level"] == "warning"
                        && issue["message"]
                            .as_str()
                            .is_some_and(|m| m.contains("http or https")))
                ),
            "got {json}"
        );
    }

    #[tokio::test]
    async fn spec_update_saves_beside_an_error_the_spec_already_had_and_reports_it() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(
            packages.join("old.yml"),
            "name: old\nhomepage: not a url\nenvironments:\n  test:\n    install: \"true\"\n",
        )
        .unwrap();
        let server = server_over(&packages, None);

        let json = tool_json(
            &server
                .spec_update(Parameters(update_description("old")))
                .await
                .unwrap(),
        );

        let written = std::fs::read_to_string(packages.join("old.yml")).unwrap();
        assert!(written.contains("A new description"), "got {json}");
        assert_eq!(json["result"]["outcome"], "clean", "got {json}");
        let rows = event_collector::validation_result_rows(&json);
        assert_eq!(rows.len(), 1, "got {json}");
        assert_eq!(rows[0]["outcome"], "failed", "got {json}");
    }

    #[tokio::test]
    async fn spec_update_of_a_clean_spec_reports_no_validation_result() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_spec(&packages, "fine", "test");
        let server = server_over(&packages, None);

        let json = tool_json(
            &server
                .spec_update(Parameters(update_description("fine")))
                .await
                .unwrap(),
        );

        assert!(
            event_collector::validation_result_rows(&json).is_empty(),
            "got {json}"
        );
    }

    // `alpha` deploying `~/.shared`, declaring `environments`, beside a `beta`
    // that deploys it in `test`.
    fn alpha_beside_beta(packages: &std::path::Path, environments: &str) {
        std::fs::write(
            packages.join("alpha.yml"),
            format!(
                "name: alpha\nenvironments: {environments}\ndotfiles:\n  - command: echo alpha\n    \
                 target: ~/.shared\n"
            ),
        )
        .unwrap();
        std::fs::write(
            packages.join("beta.yml"),
            "name: beta\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - command: \
             echo beta\n    target: ~/.shared\n",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn spec_update_reports_a_collision_it_did_not_introduce() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        alpha_beside_beta(&packages, "\n  test:\n    install: \"true\"");
        let server = server_over(&packages, None);

        let result = server
            .spec_update(Parameters(update_description("alpha")))
            .await
            .unwrap();
        let json = tool_json(&result);

        assert_ne!(result.is_error, Some(true), "got {json}");
        let written = std::fs::read_to_string(packages.join("alpha.yml")).unwrap();
        assert!(written.contains("A new description"), "got {json}");
        let rows = event_collector::validation_result_rows(&json);
        assert_eq!(rows.len(), 1, "got {json}");
        assert_eq!(rows[0]["outcome"], "failed", "got {json}");
        assert!(
            rows[0]["issues"].to_string().contains("package 'beta'"),
            "got {json}"
        );
    }

    // A spec declaring no environment is left out of the scan, so giving it one
    // brings in its collision.
    #[tokio::test]
    async fn spec_update_refuses_a_collision_it_introduces() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        alpha_beside_beta(&packages, "{}");
        let before = std::fs::read(packages.join("alpha.yml")).unwrap();
        let server = server_over(&packages, None);
        let params: UpdateParam = serde_json::from_value(serde_json::json!({
            "package": "alpha",
            "add_environment": { "name": "test", "install": "true" },
        }))
        .unwrap();

        let result = server.spec_update(Parameters(params)).await.unwrap();
        let json = tool_json(&result);

        assert_eq!(result.is_error, Some(true), "got {json}");
        assert_eq!(
            std::fs::read(packages.join("alpha.yml")).unwrap(),
            before,
            "got {json}"
        );
        let issues = json["result"]["issues"].to_string();
        assert!(
            issues.contains("dotfiles[0].target") && issues.contains("package 'beta'"),
            "got {json}"
        );
    }

    // A batch entry has the keys package, success and result. One whose update
    // reported something also has validation_result, and a clean one does not.
    #[tokio::test]
    async fn spec_update_batch_adds_the_validation_result_only_to_an_entry_that_has_one() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_spec_with_a_warning(&packages, "elsewhere");
        write_spec(&packages, "fine", "test");
        let server = server_over(&packages, None);
        let params: BatchUpdateParam = serde_json::from_value(serde_json::json!({
            "updates": [
                { "package": "elsewhere", "description": "d" },
                { "package": "fine", "description": "d" },
            ],
        }))
        .unwrap();

        let json = tool_json(&server.spec_update_batch(Parameters(params)).await.unwrap());

        let keys = |entry: &serde_json::Value| -> Vec<String> {
            let mut keys: Vec<String> = entry.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        let results = json["results"].as_array().unwrap();
        assert_eq!(
            keys(&results[0]),
            ["package", "result", "success", "validation_result"],
            "got {json}"
        );
        assert_eq!(results[0]["validation_result"]["type"], "validation_result");
        assert_eq!(results[0]["validation_result"]["outcome"], "found");
        assert_eq!(
            keys(&results[1]),
            ["package", "result", "success"],
            "got {json}"
        );
        assert_eq!(json["succeeded"], 2, "got {json}");
    }

    // A batch with a failed entry is an error result, its body unchanged, and a
    // batch with none is not.
    #[tokio::test]
    async fn spec_update_batch_is_an_error_when_an_entry_fails() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_spec(&packages, "fine", "test");
        let server = server_over(&packages, None);
        let batch = |updates: serde_json::Value| -> BatchUpdateParam {
            serde_json::from_value(serde_json::json!({ "updates": updates })).unwrap()
        };

        let mixed = server
            .spec_update_batch(Parameters(batch(serde_json::json!([
                { "package": "fine", "description": "d" },
                { "package": "nope", "description": "d" },
            ]))))
            .await
            .unwrap();
        let json = tool_json(&mixed);
        assert_eq!(mixed.is_error, Some(true), "got {json}");
        assert_eq!(json["total"], 2, "got {json}");
        assert_eq!(json["succeeded"], 1, "got {json}");
        assert_eq!(json["failed"], 1, "got {json}");
        assert_eq!(json["results"][0]["success"], true, "got {json}");
        assert_eq!(json["results"][1]["success"], false, "got {json}");

        let clean = server
            .spec_update_batch(Parameters(batch(serde_json::json!([
                { "package": "fine", "description": "e" },
            ]))))
            .await
            .unwrap();
        assert_ne!(clean.is_error, Some(true), "got {}", tool_json(&clean));
    }

    // A batch entry carries the rows the single call reports about what it could
    // not check, so its result is no cleaner than that call's.
    async fn single_and_batch_warnings(
        server: &LiveServer,
    ) -> (Vec<serde_json::Value>, serde_json::Value) {
        let single = tool_json(
            &server
                .spec_update(Parameters(update_description("alpha")))
                .await
                .unwrap(),
        );
        let params: BatchUpdateParam = serde_json::from_value(serde_json::json!({
            "updates": [{ "package": "alpha", "description": "d" }],
        }))
        .unwrap();
        let batch = tool_json(&server.spec_update_batch(Parameters(params)).await.unwrap());
        (
            event_collector::warning_rows(&single)
                .into_iter()
                .cloned()
                .collect(),
            batch["results"][0]["warnings"].clone(),
        )
    }

    fn write_alpha_with_an_entry(packages: &std::path::Path) {
        std::fs::write(
            packages.join("alpha.yml"),
            "name: alpha\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - command: \
             echo alpha\n    target: ~/.alpharc\n",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn spec_update_batch_entry_carries_the_warnings_the_single_call_reports() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_alpha_with_an_entry(&packages);
        std::fs::write(packages.join("beta.yml"), "name: [unclosed\n").unwrap();
        let server = server_over(&packages, None);

        let (single, batch) = single_and_batch_warnings(&server).await;

        assert_eq!(
            single.len(),
            1,
            "control: the single call warns, got {single:?}"
        );
        assert!(
            single[0].to_string().contains("packages/beta.yml"),
            "got {single:?}"
        );
        assert_eq!(batch, serde_json::Value::Array(single));
    }

    #[tokio::test]
    async fn spec_update_batch_entry_carries_a_skipped_spec() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        write_alpha_with_an_entry(&packages);
        // A dotfiles copy of the name packages/ claims, which does not parse.
        std::fs::write(dotfiles.join("alpha.yml"), "name: [unclosed\n").unwrap();
        let server = server_over(&packages, Some(&dotfiles));

        let (single, batch) = single_and_batch_warnings(&server).await;

        assert!(
            single
                .iter()
                .any(|row| row["type"] == "spec_skipped" && row["level"] == "warning"),
            "control: the single call reports the skipped spec, got {single:?}"
        );
        assert_eq!(batch, serde_json::Value::Array(single));
    }

    // A removal succeeds past a spec that does not parse, whose row says at level
    // `error` that it may depend on what was removed.
    #[tokio::test]
    async fn a_removal_succeeds_past_a_spec_it_could_not_read() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        write_alpha_with_an_entry(&packages);
        std::fs::write(packages.join("beta.yml"), "name: [unclosed\n").unwrap();
        let server = server_over(&packages, None);

        let params = serde_json::from_value(serde_json::json!({ "package": "alpha" })).unwrap();
        let result = server.spec_remove(Parameters(params)).await.unwrap();
        let json = tool_json(&result);

        assert_eq!(result.is_error, Some(false), "got: {json}");
        assert_eq!(json["result"]["status"], "success", "got: {json}");
        assert!(!packages.join("alpha.yml").exists());
        let skipped: Vec<_> = event_collector::warning_rows(&json)
            .into_iter()
            .map(|row| (row["type"].as_str(), row["level"].as_str()))
            .collect();
        assert_eq!(
            skipped,
            [(Some("spec_skipped"), Some("error"))],
            "got: {json}"
        );
    }

    pub(super) fn no_params() -> Parameters<NoParams> {
        Parameters(NoParams {})
    }

    pub(super) fn every_spec() -> Parameters<OneSpecParam> {
        Parameters(OneSpecParam { name: None })
    }

    pub(super) fn one_spec(name: &str) -> Parameters<OneSpecParam> {
        Parameters(OneSpecParam {
            name: Some(name.to_string()),
        })
    }

    // The JSON a tool returned.
    pub(super) fn tool_json(result: &CallToolResult) -> serde_json::Value {
        let text = &result.content[0]
            .as_text()
            .expect("tool results are text")
            .text;
        serde_json::from_str(text).unwrap()
    }

    // The shape `selfie_spec_validate_all` returns over a run with a spec that does
    // not parse, an ambiguous name and a shadowed dotfiles spec: the row types,
    // counted, and the result's keys. The message is pinned as well. Its two other
    // warnings are the shadowed spec and the notice that packages/ wins its name;
    // the unparsable spec is counted once, as unparsable.
    #[tokio::test]
    async fn validate_all_reports_each_unvalidated_file_in_a_fixed_shape() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let spec = "name: X\nenvironments:\n  test:\n    install: \"true\"\n";
        std::fs::write(packages.join("good.yml"), spec.replace('X', "good")).unwrap();
        std::fs::write(packages.join("nv.yml"), spec.replace('X', "nv")).unwrap();
        std::fs::write(packages.join("nv.yaml"), spec.replace('X', "nv")).unwrap();
        std::fs::write(packages.join("broken.yml"), "environments: {oops\n").unwrap();
        // Shadowed by the package spec of the same name, so it is only a warning.
        std::fs::write(dotfiles.join("good.yaml"), "name: good\nenvironments: [\n").unwrap();

        let server = server_over(&packages, Some(&dotfiles));
        let json = tool_json(&server.spec_validate_all(no_params()).await.unwrap());

        let mut types: Vec<&str> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["type"].as_str().unwrap())
            .collect();
        types.sort_unstable();
        assert_eq!(
            types,
            [
                "package_refused",
                "spec_skipped",
                "spec_skipped",
                "validation_result",
                "warning",
            ],
            "got: {json}"
        );

        let mut keys: Vec<&str> = json["result"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["message", "outcome", "status", "steps"],
            "got: {json}"
        );
        assert_eq!(json["result"]["status"], "failed", "got: {json}");
        assert_eq!(
            json["result"]["message"],
            "Spec validation completed in environment 'test': 1 package(s) validated, 0 with \
             errors, 0 with warnings, 1 unparsable, 1 ambiguous or unlistable, 2 other warning(s)",
            "got: {json}"
        );
    }

    // Each spec that does not parse says whether it failed the run: one in
    // packages/ does, and one in dotfiles/ under a name packages/ claims does not.
    #[tokio::test]
    async fn validate_all_gives_each_skipped_spec_the_level_that_decided_the_run() {
        const GOOD: &str = "name: good\nenvironments:\n  test:\n    install: \"true\"\n";
        const BAD: &str = "environments: {oops\n";
        let error = ("packages/broken.yml", "error");
        let warning = ("dotfiles/good.yaml", "warning");
        let loose = ("dotfiles/loose.yml", "error");
        for (bad_files, expected, status) in [
            (vec![], vec![], "success"),
            (vec![error.0], vec![error], "failed"),
            (vec![warning.0], vec![warning], "found"),
            (vec![loose.0], vec![loose], "failed"),
            (vec![error.0, warning.0], vec![warning, error], "failed"),
        ] {
            let temp = tempfile::TempDir::new().unwrap();
            let packages = temp.path().join("packages");
            let dotfiles = temp.path().join("dotfiles");
            std::fs::create_dir_all(&packages).unwrap();
            std::fs::create_dir_all(&dotfiles).unwrap();
            std::fs::write(packages.join("good.yml"), GOOD).unwrap();
            for file in &bad_files {
                std::fs::write(temp.path().join(file), BAD).unwrap();
            }

            let server = server_over(&packages, Some(&dotfiles));
            let result = server.spec_validate_all(no_params()).await.unwrap();
            let json = tool_json(&result);

            let mut levels: Vec<(&str, &str)> = json["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["type"] == "spec_skipped")
                .map(|row| {
                    let path = std::path::Path::new(row["path"].as_str().unwrap());
                    let path = path.strip_prefix(temp.path()).unwrap();
                    (path.to_str().unwrap(), row["level"].as_str().unwrap())
                })
                .collect();
            levels.sort_unstable();
            assert_eq!(levels, expected, "got: {json}");
            assert_eq!(json["result"]["status"], status, "got: {json}");
            assert_eq!(result.is_error, Some(status == "failed"), "got: {json}");
        }
    }

    // An assistant that asks where dotfiles live gets an answer. Every dotfile
    // tool resolves paths against this directory, and until it was reported the
    // only way to learn it was to infer it from a path in some other result.
    #[tokio::test]
    async fn config_get_reports_a_configured_dotfiles_directory() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let dotfiles = temp.path().join("elsewhere");

        let server = server_over(&packages, Some(&dotfiles));
        let json = tool_json(&server.config_get(no_params()).await.unwrap());

        assert_eq!(
            json["dotfiles_directory"].as_str(),
            Some(dotfiles.display().to_string().as_str()),
            "got: {json}"
        );
    }

    // Unset, the sibling default applies, and the field carries that rather
    // than going absent -- one shape either way.
    #[tokio::test]
    async fn config_get_reports_the_default_dotfiles_directory_when_none_is_set() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();

        let server = server_over(&packages, None);
        let json = tool_json(&server.config_get(no_params()).await.unwrap());

        assert_eq!(
            json["dotfiles_directory"].as_str(),
            Some(temp.path().join("dotfiles").display().to_string().as_str()),
            "got: {json}"
        );
    }

    // A configured state directory is echoed as given; it is where the deploy
    // state the deploy and drift tools read lives.
    #[tokio::test]
    async fn config_get_reports_a_configured_state_directory() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let state = temp.path().join("state");

        let server = server_with(&packages, None, Some(&state));
        let json = tool_json(&server.config_get(no_params()).await.unwrap());

        assert_eq!(
            json["state_directory"].as_str(),
            Some(state.display().to_string().as_str()),
            "got: {json}"
        );
    }

    // Unset, the field carries the default under the home directory rather
    // than going absent, so a consumer reads one shape either way.
    #[tokio::test]
    async fn config_get_reports_the_default_state_directory_when_none_is_set() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();

        let server = server_with(&packages, None, None);
        let json = tool_json(&server.config_get(no_params()).await.unwrap());

        let reported = json["state_directory"]
            .as_str()
            .unwrap_or_else(|| panic!("the default must be reported, got: {json}"));
        assert!(
            std::path::Path::new(reported).is_absolute()
                && reported.ends_with("/.local/state/selfie"),
            "the default is the XDG state home under the home directory, got: {reported}"
        );
    }

    // Returns `selfie_config_get`'s answer from a server whose runner resolved
    // `shell`.
    async fn config_under_shell(shell: &str) -> serde_json::Value {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();

        let server = server_running(&packages, None, None, |config| {
            ShellCommandRunner::login_shell_with(Some(shell.into()), config.command_timeout())
        });
        tool_json(&server.config_get(no_params()).await.unwrap())
    }

    // An assistant rarely sees this server's stderr, so the shell selfie
    // replaced has to reach it through a tool response.
    #[tokio::test]
    async fn config_get_reports_the_shell_selfie_replaced() {
        let json = config_under_shell("/bin/tcsh").await;

        let fallback = &json["shell_fallback"];
        assert_eq!(fallback["kind"], "unsupported", "{json}");
        assert_eq!(fallback["shell"], "/bin/tcsh", "{json}");
        let message = fallback["message"].as_str().unwrap();
        assert!(message.contains("/bin/tcsh"), "{message}");
        assert!(message.contains("/bin/sh -l"), "{message}");
    }

    #[tokio::test]
    async fn config_get_reports_no_fallback_for_a_shell_selfie_uses() {
        let json = config_under_shell("/bin/sh").await;

        assert!(json["shell_fallback"].is_null(), "{json}");
    }

    // A configured value with no usable resolution is null rather than echoed:
    // a relative path is refused by every command that would read the state,
    // and reporting it as the directory in effect would say otherwise.
    #[tokio::test]
    async fn config_get_reports_null_for_an_unresolvable_state_directory() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();

        let server = server_with(
            &packages,
            None,
            Some(std::path::Path::new("relative/state")),
        );
        let json = tool_json(&server.config_get(no_params()).await.unwrap());

        assert!(
            json["state_directory"].is_null(),
            "an unresolvable state directory must be null, got: {json}"
        );
        assert!(
            json.get("state_directory").is_some(),
            "the field must be present even when null, got: {json}"
        );
    }

    // An assistant reading the list result has no stderr to look at, so the
    // missing directory has to be a row in the result itself.
    #[tokio::test]
    async fn the_list_tool_reports_a_configured_dotfiles_directory_that_is_missing() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let dotfiles = temp.path().join("missing-dotfiles");

        let server = server_over(&packages, Some(&dotfiles));
        let json = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());

        let warnings: Vec<&str> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "warning")
            .filter_map(|row| row["message"].as_str())
            .collect();
        assert_eq!(warnings.len(), 1, "got: {json}");
        assert!(
            warnings[0].starts_with("Dotfiles directory ")
                && warnings[0].contains(&format!("{} does not exist", dotfiles.display())),
            "got: {}",
            warnings[0]
        );
    }

    // A package directory and a dotfiles directory each holding a spec that does
    // not parse, beside a package `good` deploying `t.conf`, a file `track.me` to
    // track and `also.me` to track into `good`, and a state directory. Returns
    // the temporary directory and the two spec directories.
    fn two_unreadable_specs() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(packages.join("t.conf"), "T").unwrap();
        std::fs::write(
            packages.join("good.yml"),
            format!(
                "name: good\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
                 - source: \"t.conf\"\n    target: \"{}\"\n",
                temp.path().join("t.conf").display()
            ),
        )
        .unwrap();
        std::fs::write(packages.join("broken.yml"), "environments: {oops\n").unwrap();
        std::fs::write(dotfiles.join("loose.yml"), "environments: {oops\n").unwrap();
        std::fs::write(temp.path().join("track.me"), "M").unwrap();
        std::fs::write(temp.path().join("also.me"), "A").unwrap();
        // There already, so no run warns that it is missing.
        std::fs::create_dir_all(temp.path().join("state")).unwrap();
        (temp, packages, dotfiles)
    }

    // The row types `json` carries, sorted.
    fn row_types(json: &serde_json::Value) -> Vec<String> {
        let mut types: Vec<String> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["type"].as_str().unwrap().to_string())
            .collect();
        types.sort_unstable();
        types
    }

    // The messages of `json`'s `warning` rows, in order.
    fn warnings(json: &serde_json::Value) -> Vec<String> {
        json["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "warning")
            .map(|row| row["message"].as_str().unwrap().to_string())
            .collect()
    }

    const UNCHECKED_LINE: &str = "Collisions with these were not checked, since selfie could \
                                  not use them: packages/broken.yml, dotfiles/loose.yml";

    // Deploying everything over two specs it could not read names both in one
    // `warning` row, after their `spec_skipped` rows, and its other rows keep
    // their shape.
    #[tokio::test]
    async fn deploying_everything_names_what_it_could_not_check_in_one_row() {
        let (temp, packages, dotfiles) = two_unreadable_specs();
        let server = server_with(&packages, Some(&dotfiles), Some(&temp.path().join("state")));

        let json = tool_json(
            &server
                .selfie_dotfiles_deploy(Parameters(DeployParam {
                    name: None,
                    dry_run: true,
                    auto_accept: false,
                }))
                .await
                .unwrap(),
        );

        assert_eq!(
            row_types(&json),
            ["dotfile_skipped", "spec_skipped", "spec_skipped", "warning"],
            "got: {json}"
        );
        assert_eq!(warnings(&json), [UNCHECKED_LINE], "got: {json}");
    }

    // Deploys one entry that copies a repository file, whose `mode` is `mode`, over a
    // target holding a token the repository copy lacks, and returns the tool's text.
    async fn deploy_over_a_token(
        name: Option<&str>,
        mode: Option<&str>,
        [in_repository, on_target]: [u32; 2],
        dry_run: bool,
        auto_accept: bool,
    ) -> String {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let target = temp.path().join(".npmrc");
        let source = packages.join("npmrc");
        std::fs::write(&source, "registry=r\n").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(in_repository)).unwrap();
        std::fs::write(
            packages.join("npm.yml"),
            format!(
                "name: npm\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
                 - source: npmrc\n    target: \"{}\"\n{}",
                target.display(),
                mode.map_or(String::new(), |mode| format!("    mode: \"{mode}\"\n"))
            ),
        )
        .unwrap();
        std::fs::write(
            &target,
            format!(
                "registry=r\n_authToken={}\n",
                test_common::secrets::FIXTURE_TOKEN
            ),
        )
        .unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(on_target)).unwrap();
        let state = temp.path().join("state");
        let server = server_with(&packages, None, Some(&state));

        let result = server
            .selfie_dotfiles_deploy(Parameters(DeployParam {
                name: name.map(str::to_string),
                dry_run,
                auto_accept,
            }))
            .await
            .unwrap();
        result.content[0].as_text().unwrap().text.clone()
    }

    // The tool's answer goes to a model's transcript, so it holds nothing of a private
    // entry's files, whether or not anything was to be written.
    #[tokio::test]
    async fn the_conflict_of_a_private_entry_returns_no_content() {
        use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

        let runs = [(false, false), (true, false), (false, true)];
        let private = [
            (Some("0600"), [0o644; 2], "private_entry"),
            (None, [0o644, 0o600], "owner_only_file"),
            (None, [0o600, 0o644], "owner_only_file"),
        ];
        let names = [
            (None, "selfie dotfiles deploy"),
            (Some("npm"), "selfie dotfiles deploy npm"),
        ];
        for ((name, command), (dry_run, auto_accept), (mode, on_disk, reason)) in
            names.into_iter().flat_map(|name| {
                runs.into_iter()
                    .flat_map(move |run| private.map(|entry| (name, run, entry)))
            })
        {
            let text = deploy_over_a_token(name, mode, on_disk, dry_run, auto_accept).await;

            assert_secret_free(&text, FIXTURE_TOKEN, "the tool's answer");
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            let row = json["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["type"] == "dotfile_conflict")
                .unwrap_or_else(|| panic!("no conflict row: {json}"));
            assert_eq!(row["diff"], serde_json::Value::Null, "{json}");
            assert_eq!(
                row["hidden"],
                serde_json::json!({
                    "reason": reason,
                    "message": format!(
                        "auto_accept has no effect on this conflict. Only the user can accept \
                         it, by running `{command}` in a terminal."
                    ),
                    "resolved_lines": 1,
                    "current_lines": 2
                }),
                "{json}"
            );
        }

        // A mode in the spec that shares the file wins over the files' own.
        for (mode, on_disk) in [(None, [0o644; 2]), (Some("0644"), [0o600; 2])] {
            let shown = deploy_over_a_token(None, mode, on_disk, true, false).await;
            assert!(shown.contains(FIXTURE_TOKEN), "{mode:?}: {shown}");
        }
    }

    // `auto_accept` leaves the two private ones' conflicts. The mode is set where that
    // only takes permissions away.
    #[tokio::test]
    async fn a_conflicts_mode_loses_permissions_and_is_given_none() {
        let set = ("dotfile_mode_set", "0644", "0600");
        for (wanted, found, dry_run, auto_accept, expected) in [
            ("0600", 0o644, false, true, vec![set]),
            (
                "0644",
                0o600,
                false,
                false,
                vec![("dotfile_mode_pending", "0600", "0644")],
            ),
            (
                "0700",
                0o644,
                false,
                true,
                vec![set, ("dotfile_mode_pending", "0600", "0700")],
            ),
            (
                "0700",
                0o644,
                true,
                false,
                vec![set, ("dotfile_mode_pending", "0600", "0700")],
            ),
        ] {
            let text =
                deploy_over_a_token(None, Some(wanted), [found; 2], dry_run, auto_accept).await;

            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            let rows: Vec<_> = json["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| {
                    let kind = row["type"].as_str().unwrap();
                    kind == "dotfile_conflict" || kind.starts_with("dotfile_mode_")
                })
                .collect();
            assert_eq!(rows[0]["type"], "dotfile_conflict", "{json}");
            let modes: Vec<_> = rows[1..]
                .iter()
                .map(|row| {
                    let text = |key: &str| row[key].as_str().unwrap();
                    (text("type"), text("found"), text("wanted"))
                })
                .collect();
            assert_eq!(modes, expected, "{json}");
        }
    }

    // Two packages and a standalone spec, none deployed, beside a package that does
    // not parse.
    fn specs_to_name() -> (tempfile::TempDir, LiveServer) {
        let temp = tempfile::tempdir().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        for (directory, name) in [
            (&packages, "alpha"),
            (&packages, "beta"),
            (&dotfiles, "starship"),
        ] {
            std::fs::create_dir_all(directory).unwrap();
            std::fs::write(directory.join(format!("{name}rc")), "repo").unwrap();
            std::fs::write(
                directory.join(format!("{name}.yml")),
                format!(
                    "name: {name}\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
                     - source: {name}rc\n    target: {}\n",
                    temp.path().join(format!("{name}-target")).display()
                ),
            )
            .unwrap();
        }
        std::fs::write(packages.join("broken.yml"), "name: [unclosed\n").unwrap();
        std::fs::create_dir(temp.path().join("state")).unwrap();
        let server = server_with(&packages, Some(&dotfiles), Some(&temp.path().join("state")));
        (temp, server)
    }

    #[tokio::test]
    async fn the_drift_tool_checks_only_the_named_spec() {
        let (_temp, server) = specs_to_name();

        for name in ["alpha", "starship"] {
            let result = server.selfie_dotfiles_drift(one_spec(name)).await.unwrap();
            let json = tool_json(&result);
            assert_eq!(result.is_error, Some(false), "{json}");
            assert_eq!(
                row_types(&json),
                ["dotfile_drift_detected", "warning"],
                "{json}"
            );
            let rows = json["data"].to_string();
            assert!(rows.contains(&format!("{name}-target")), "{json}");
            assert_eq!(json["result"]["status"], "found", "{json}");
        }

        let result = server.selfie_dotfiles_drift(every_spec()).await.unwrap();
        assert_eq!(result.is_error, Some(true), "the broken spec is a refusal");
    }

    #[tokio::test]
    async fn the_list_tool_lists_only_the_named_spec() {
        let (_temp, server) = specs_to_name();

        for (name, other) in [("alpha", "starship"), ("starship", "alpha")] {
            let result = server.selfie_dotfiles_list(one_spec(name)).await.unwrap();
            let json = tool_json(&result);
            assert_eq!(json["result"]["status"], "success", "{json}");
            assert!(
                json.to_string().contains(&format!("{name}-target")),
                "{json}"
            );
            assert!(!json.to_string().contains(other), "{json}");
            assert!(!json.to_string().contains("broken"), "{json}");
        }

        let json = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());
        assert_eq!(json["result"]["status"], "found", "{json}");
    }

    // Each row's `package` is the spec file's name, which the tools take as `name`,
    // whatever `name:` the file declares.
    #[tokio::test]
    async fn the_list_tool_labels_entries_by_spec_file_name() {
        let (temp, server) = specs_to_name();
        let packages = temp.path().join("packages");
        let yaml = std::fs::read_to_string(packages.join("alpha.yml")).unwrap();
        std::fs::write(
            packages.join("nvim.yml"),
            yaml.replace("name: alpha", "name: beta"),
        )
        .unwrap();

        let result = server.selfie_dotfiles_list(one_spec("nvim")).await.unwrap();

        let json = tool_json(&result);
        assert_eq!(json["data"][0]["entries"][0]["package"], "nvim", "{json}");
    }

    // A name that finds nothing gives the result the deploy tool gives, field for
    // field.
    #[tokio::test]
    async fn a_name_no_spec_answers_fails_as_the_deploy_tool_does() {
        let (_temp, server) = specs_to_name();

        for (name, reason) in [("ghost", "not_found"), ("broken", "not_loaded")] {
            let params: DeployParam =
                serde_json::from_value(serde_json::json!({ "name": name })).unwrap();
            let deploy = server
                .selfie_dotfiles_deploy(Parameters(params))
                .await
                .unwrap();
            let deploy = tool_json(&deploy);
            for result in [
                server.selfie_dotfiles_drift(one_spec(name)).await.unwrap(),
                server.selfie_dotfiles_list(one_spec(name)).await.unwrap(),
            ] {
                let json = tool_json(&result);
                assert_eq!(result.is_error, Some(true), "{json}");
                assert_eq!(json["result"]["reason"], reason, "{json}");
                assert_eq!(json["result"], deploy["result"], "{json}");
            }
        }
    }

    // Drift names both the same way.
    #[tokio::test]
    async fn drift_names_what_it_could_not_check_in_one_row() {
        let (temp, packages, dotfiles) = two_unreadable_specs();
        let server = server_with(&packages, Some(&dotfiles), Some(&temp.path().join("state")));

        let json = tool_json(&server.selfie_dotfiles_drift(every_spec()).await.unwrap());

        assert_eq!(
            row_types(&json),
            [
                "dotfile_drift_detected",
                "spec_skipped",
                "spec_skipped",
                "warning"
            ],
            "got: {json}"
        );
        assert_eq!(warnings(&json), [UNCHECKED_LINE], "got: {json}");
    }

    // An installed-by check of every package that leaves out a name two files claim is refused,
    // as the CLI's exit code says.
    #[tokio::test]
    async fn checking_installed_by_all_over_an_ambiguous_name_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        for file in ["tool.yml", "tool.yaml"] {
            std::fs::write(
                temp.path().join(file),
                "name: tool\nenvironments:\n  test:\n    install: \"true\"\n    installed_by: echo tool\n",
            )
            .unwrap();
        }
        let server = server_with(temp.path(), None, None);

        let result = server.package_installed_by_all(no_params()).await.unwrap();

        assert_eq!(result.is_error, Some(true));
        let json = tool_json(&result);
        assert_eq!(json["result"]["status"], "refused", "got: {json}");
        assert_eq!(json["result"]["outcome"], "failed", "got: {json}");
        assert_eq!(json["result"]["refused"], 1, "got: {json}");
    }

    // An install of every package names each one under what became of it, a dry
    // run installs none of them, and a failure is an error result.
    #[tokio::test]
    async fn installing_all_names_each_package_under_its_outcome() {
        let temp = tempfile::tempdir().unwrap();
        for (name, install, check, needs) in [
            ("bad", "false", "    check: \"false\"\n", ""),
            (
                "blocked",
                "true",
                "    check: \"false\"\n",
                "    dependencies: [bad]\n",
            ),
            (
                "good",
                "touch good.ok",
                "    check: test -e good.ok\n",
                "    dependencies: [helper]\n",
            ),
            ("helper", "touch helper.ok", "", ""),
            ("unchecked", "touch unchecked.ok", "", ""),
        ] {
            std::fs::write(
                temp.path().join(format!("{name}.yml")),
                format!(
                    "name: {name}\nenvironments:\n  test:\n    install: \"{install}\"\n{check}{needs}"
                ),
            )
            .unwrap();
        }
        let server = server_with(temp.path(), None, None);
        let install_all = |dry_run| {
            server.package_install_all(Parameters(InstallAllParam {
                dry_run,
                deploy_dotfiles: false,
            }))
        };

        let planned = install_all(true).await.unwrap();
        assert_eq!(planned.is_error, Some(false));
        let json = tool_json(&planned);
        assert_eq!(json["result"]["dry_run"], true, "got: {json}");
        assert_eq!(
            json["result"]["installed"],
            serde_json::json!(["bad", "blocked", "good"]),
            "got: {json}"
        );
        assert!(!temp.path().join("good.ok").exists());

        let result = install_all(false).await.unwrap();
        assert_eq!(result.is_error, Some(true));
        let json = tool_json(&result);
        let fields = &json["result"];
        assert_eq!(fields["status"], "failed", "got: {json}");
        assert_eq!(fields["dry_run"], false);
        assert_eq!(fields["not_installed_count"], 3);
        for (field, names) in [
            ("installed", ["good"]),
            ("dependencies", ["helper"]),
            ("failed", ["bad"]),
            ("not_tried", ["blocked"]),
            ("no_check", ["unchecked"]),
        ] {
            assert_eq!(fields[field], serde_json::json!(names), "{field}: {json}");
        }
        let rows = json["data"].as_array().unwrap();
        let row = |kind: &str| rows.iter().find(|row| row["type"] == kind).unwrap();
        assert_eq!(row("install_failed")["package"], "bad");
        assert_eq!(row("install_failed")["kind"], "execution_failed");
        assert_eq!(row("install_not_tried")["needs"], "bad");
        assert_eq!(row("install_settled")["settled"], "installed");
    }

    // A package directory where `app` needs `lib` and `left` has no check. Each
    // but `left` deploys one file, and `lib`'s target already holds other content.
    fn dotfiles_to_deploy() -> (tempfile::TempDir, LiveServer) {
        let temp = tempfile::tempdir().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        for (name, check, needs) in [
            (
                "app",
                "    check: test -e app.ok\n",
                "    dependencies: [lib]\n",
            ),
            ("lib", "    check: \"true\"\n", ""),
            ("left", "", ""),
        ] {
            std::fs::write(packages.join(format!("{name}.conf")), "from the repo\n").unwrap();
            std::fs::write(
                packages.join(format!("{name}.yml")),
                format!(
                    "name: {name}\nenvironments:\n  test:\n    install: touch {name}.ok\n{check}{needs}\
                     dotfiles:\n  - source: {name}.conf\n    target: \"{}\"\n",
                    temp.path().join(name).display()
                ),
            )
            .unwrap();
        }
        std::fs::write(temp.path().join("lib"), "mine\n").unwrap();
        let state = temp.path().join("state");
        let server = server_with(&packages, None, Some(&state));
        (temp, server)
    }

    // An install that deploys gives each result as its own tool would, and skips a
    // conflict without failing the call. One that was not asked to deploys nothing.
    #[tokio::test]
    async fn an_install_deploys_dotfiles_only_when_asked() {
        let (temp, server) = dotfiles_to_deploy();
        let install = |deploy_dotfiles| {
            server.package_install(Parameters(InstallParam {
                package: "app".to_string(),
                skip_recommends: false,
                deploy_dotfiles,
            }))
        };

        let plain = tool_json(&install(false).await.unwrap());
        assert_eq!(plain["result"]["status"], "success", "got: {plain}");
        assert!(plain["result"].get("install").is_none(), "got: {plain}");
        assert!(!temp.path().join("app").exists());

        let result = install(true).await.unwrap();
        assert_eq!(result.is_error, Some(false));
        let json = tool_json(&result);
        let fields = &json["result"];
        assert_eq!(fields["status"], "success", "got: {json}");
        assert_eq!(fields["outcome"], "clean", "got: {json}");
        assert_eq!(fields["install"]["status"], "success", "got: {json}");
        assert_eq!(fields["dotfiles"]["refused"], 0, "got: {json}");
        assert_eq!(fields["dotfiles_not_deployed"], serde_json::json!([]));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("app")).unwrap(),
            "from the repo\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("lib")).unwrap(),
            "mine\n"
        );
        let rows: Vec<_> = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| match row["type"].as_str().unwrap() {
                "dotfiles_of_package" => Some(row["package"].as_str().unwrap()),
                kind @ ("dotfile_conflict" | "dotfile_deployed") => Some(kind),
                _ => None,
            })
            .collect();
        assert_eq!(rows, ["lib", "dotfile_conflict", "app", "dotfile_deployed"]);
    }

    // A bulk install that deploys names a package its check cannot answer for,
    // with the command that deploys it, and a dry run of it writes nothing.
    #[tokio::test]
    async fn installing_all_deploys_dotfiles_only_when_asked() {
        let (temp, server) = dotfiles_to_deploy();
        let install_all = |dry_run, deploy_dotfiles| {
            server.package_install_all(Parameters(InstallAllParam {
                dry_run,
                deploy_dotfiles,
            }))
        };

        let preview = tool_json(&install_all(true, true).await.unwrap());
        assert_eq!(preview["result"]["install"]["dry_run"], true);
        assert!(preview["result"]["dotfiles"].is_object(), "got: {preview}");
        assert!(!temp.path().join("packages/app.ok").exists());
        assert!(!temp.path().join("app").exists());

        let plain = tool_json(&install_all(false, false).await.unwrap());
        assert_eq!(plain["result"]["installed"], serde_json::json!(["app"]));
        assert!(!temp.path().join("app").exists());

        let json = tool_json(&install_all(false, true).await.unwrap());
        assert_eq!(
            json["result"]["dotfiles_not_deployed"],
            serde_json::json!([{
                "package": "left",
                "reason": "no_check_command",
                "deploy_command": "selfie dotfiles deploy left",
            }]),
            "got: {json}"
        );
        assert!(temp.path().join("app").exists());
        assert!(!temp.path().join("left").exists());
    }

    // A package that did not install is named with the call's own command, with the
    // options the call was given, and the deploy that covered none says so. A call
    // for a package with no spec starts no deploy.
    #[tokio::test]
    async fn a_package_that_did_not_install_is_named_with_the_install_again() {
        let (temp, server) = dotfiles_to_deploy();
        let spec = temp.path().join("packages/left.yml");
        let broken = std::fs::read_to_string(&spec)
            .unwrap()
            .replace("touch left.ok", "\"false\"");
        std::fs::write(&spec, broken).unwrap();
        let install = async |package: &str| {
            let params = InstallParam {
                package: package.to_string(),
                skip_recommends: true,
                deploy_dotfiles: true,
            };
            let result = server.package_install(Parameters(params)).await.unwrap();
            assert_eq!(result.is_error, Some(true));
            tool_json(&result)
        };

        let json = install("left").await;
        assert_eq!(
            json["result"]["dotfiles_not_deployed"],
            serde_json::json!([{
                "package": "left",
                "reason": "not_installed",
                "deploy_command": "selfie package install --no-recommends --deploy-dotfiles left",
            }]),
            "got: {json}"
        );
        assert_eq!(json["result"]["dotfiles"]["status"], "nothing_deployed");

        let json = install("nosuch").await;
        assert_eq!(json["result"]["dotfiles"], serde_json::Value::Null);
        assert_eq!(
            json["result"]["dotfiles_not_deployed"],
            serde_json::json!([])
        );
        assert_eq!(json["result"]["install"]["status"], "failure");
    }

    // With the package directory unreadable after the install, the call says it could
    // not tell which dotfiles it left out, though no package is there to deploy.
    #[tokio::test]
    async fn an_install_whose_specs_cannot_be_read_afterwards_fails() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(
            packages.join("app.yml"),
            "name: app\nenvironments:\n  test:\n    install: \"false\"\n    \
             check: chmod 300 .; false\n",
        )
        .unwrap();
        let server = server_with(&packages, None, Some(&temp.path().join("state")));

        let result = server
            .package_install_all(Parameters(InstallAllParam {
                dry_run: false,
                deploy_dotfiles: true,
            }))
            .await;
        std::fs::set_permissions(&packages, std::fs::Permissions::from_mode(0o700)).unwrap();

        let result = result.unwrap();
        assert_eq!(result.is_error, Some(true));
        let json = tool_json(&result);
        let dotfiles = &json["result"]["dotfiles"];
        assert_eq!(dotfiles["outcome"], "failed", "got: {json}");
        assert!(
            dotfiles["error"].as_str().unwrap().contains("packages"),
            "got: {json}"
        );
    }

    // Sync status relays drift's warnings, but not that one: it counts what the
    // check could not complete, and the two specs are already counted as refused.
    #[tokio::test]
    async fn sync_status_neither_relays_nor_counts_the_unchecked_line() {
        let (temp, packages, dotfiles) = two_unreadable_specs();
        // Status reads the package directory's repository before it checks drift.
        let init = test_common::isolated_git()
            .args(["init", "--quiet"])
            .current_dir(&packages)
            .status()
            .unwrap();
        assert!(init.success());
        let server = server_with(&packages, Some(&dotfiles), Some(&temp.path().join("state")));

        let result = server.selfie_sync_status(no_params()).await.unwrap();
        let json = tool_json(&result);

        assert_eq!(
            row_types(&json),
            [
                "spec_skipped",
                "spec_skipped",
                "sync_drift_summary",
                "sync_repo_status"
            ],
            "got: {json}"
        );
        assert!(warnings(&json).is_empty(), "got: {json}");
        // The refusals make the result an error, as they make the CLI exit 1.
        assert_eq!(result.is_error, Some(true), "got: {json}");
        assert_eq!(json["result"]["status"], "refused", "got: {json}");
        assert_eq!(json["result"]["refused"], 2, "got: {json}");
    }

    // A track names each spec it could not check by full path, about the one
    // file it tracks, for a package and for a standalone spec alike.
    #[tokio::test]
    async fn a_track_names_what_it_could_not_check_by_full_path() {
        let (temp, packages, dotfiles) = two_unreadable_specs();
        let server = server_with(&packages, Some(&dotfiles), Some(&temp.path().join("state")));
        let tracked = temp.path().join("track.me").display().to_string();
        let expected = [
            format!(
                "Could not check {} for an entry deploying this file: it could not be loaded",
                packages.join("broken.yml").display()
            ),
            format!(
                "Could not check {} for an entry deploying this file: it could not be loaded",
                dotfiles.join("loose.yml").display()
            ),
        ];

        let standalone = tool_json(
            &server
                .selfie_dotfiles_track(Parameters(TrackDotfileParam {
                    package: None,
                    name: Some("me".to_string()),
                    file: tracked.clone(),
                    mode: None,
                    no_mode: false,
                }))
                .await
                .unwrap(),
        );
        assert_eq!(warnings(&standalone), expected, "got: {standalone}");

        let into_package = tool_json(
            &server
                .selfie_dotfiles_track(Parameters(TrackDotfileParam {
                    package: Some("good".to_string()),
                    name: None,
                    file: temp.path().join("also.me").display().to_string(),
                    mode: None,
                    no_mode: false,
                }))
                .await
                .unwrap(),
        );
        assert_eq!(warnings(&into_package), expected, "got: {into_package}");
    }

    // A track into a package or a standalone spec detects a private mode, takes one
    // from `mode`, writes none for `no_mode`, and answers with the mode the entry has.
    #[tokio::test]
    async fn a_track_writes_the_mode_asked_for() {
        use std::os::unix::fs::PermissionsExt as _;

        for (mode, no_mode, written) in [
            (None, false, Some("0600")),
            (Some("644"), false, Some("0644")),
            (None, true, None),
        ] {
            let temp = tempfile::TempDir::new().unwrap();
            let [packages, dotfiles, state] = ["packages", "dotfiles", "state"].map(|name| {
                let directory = temp.path().join(name);
                std::fs::create_dir(&directory).unwrap();
                directory
            });
            let app = "name: app\nenvironments:\n  test:\n    install: \"true\"\n";
            std::fs::write(packages.join("app.yml"), app).unwrap();
            let file = |name: &str| {
                let path = temp.path().join(name);
                std::fs::write(&path, "x\n").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                path.display().to_string()
            };
            let server = server_with(&packages, Some(&dotfiles), Some(&state));

            let standalone = server
                .selfie_dotfiles_track(Parameters(TrackDotfileParam {
                    package: None,
                    name: Some("me".to_string()),
                    file: file("standalone"),
                    mode: mode.map(str::to_string),
                    no_mode,
                }))
                .await
                .unwrap();
            let into_package = server
                .selfie_dotfiles_track(Parameters(TrackDotfileParam {
                    package: Some("app".to_string()),
                    name: None,
                    file: file("packaged"),
                    mode: mode.map(str::to_string),
                    no_mode,
                }))
                .await
                .unwrap();

            for (result, spec) in [
                (standalone, dotfiles.join("me.yml")),
                (into_package, packages.join("app.yml")),
            ] {
                let json = tool_json(&result);
                assert_eq!(json["result"]["status"], "success", "{json}");
                assert_eq!(json["result"]["mode"], serde_json::json!(written), "{json}");
                let spec = std::fs::read_to_string(spec).unwrap();
                assert_eq!(spec.contains("mode:"), written.is_some(), "{spec}");
                assert!(written.is_none_or(|mode| spec.contains(mode)), "{spec}");
                // With no mode, the file's own 0600 makes the entry private.
                let private = usize::from(written.is_none_or(|mode| mode == "0600"));
                assert_eq!(warnings(&json).len(), private, "{json}");
            }
        }
    }

    // The file's destination comes from exactly one of `package` and `name`, so a
    // call with neither or both is refused before anything is written.
    #[tokio::test]
    async fn a_track_with_neither_or_both_destinations_writes_nothing() {
        let temp = tempfile::TempDir::new().unwrap();
        let [packages, dotfiles, state] = ["packages", "dotfiles", "state"].map(|name| {
            let directory = temp.path().join(name);
            std::fs::create_dir(&directory).unwrap();
            directory
        });
        write_spec(&packages, "app", "test");
        let spec = std::fs::read_to_string(packages.join("app.yml")).unwrap();
        let file = temp.path().join("rc");
        std::fs::write(&file, "x\n").unwrap();
        let server = server_with(&packages, Some(&dotfiles), Some(&state));

        for (package, name, said) in [
            (None, None, "Give `package`"),
            (Some("app"), Some("me"), "contradict each other"),
        ] {
            let error = server
                .selfie_dotfiles_track(Parameters(TrackDotfileParam {
                    package: package.map(str::to_string),
                    name: name.map(str::to_string),
                    file: file.display().to_string(),
                    mode: None,
                    no_mode: false,
                }))
                .await
                .expect_err("the destination is refused");

            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(error.message.contains(said), "{}", error.message);
            assert_eq!(
                std::fs::read_to_string(packages.join("app.yml")).unwrap(),
                spec
            );
            assert_eq!(std::fs::read_dir(&packages).unwrap().count(), 1);
            assert_eq!(std::fs::read_dir(&dotfiles).unwrap().count(), 0);
            assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0);
        }
    }

    // The CLI refuses the same three, as flags.
    #[test]
    fn a_tracks_mode_that_cannot_be_used_is_invalid_params() {
        for (mode, no_mode, said) in [
            ("0800", false, "not three or four octal digits. Use three"),
            (
                "4755",
                false,
                "sets the setuid, setgid or sticky bit. Use a mode",
            ),
            ("0600", true, "contradict each other"),
        ] {
            let error = track_mode(Some(mode), no_mode).unwrap_err();
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(error.message.contains(said), "{}", error.message);
        }
    }

    // A named deploy's result carries no finding about a name it was not asked
    // for, not another name's ambiguity and not another spec it could not load.
    // It names each as a spec it could not check for a target it deploys, in a
    // `warning` row, and its other rows keep their shape.
    #[tokio::test]
    async fn a_named_deploy_names_other_specs_only_as_unchecked() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let target = temp.path().join("t.conf");
        std::fs::write(packages.join("t.conf"), "T").unwrap();
        let spec = format!(
            "name: X\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"t.conf\"\n    target: \"{}\"\n",
            target.display()
        );
        std::fs::write(packages.join("good.yml"), spec.replace("X", "good")).unwrap();
        std::fs::write(packages.join("nv.yml"), spec.replace("X", "nv")).unwrap();
        std::fs::write(packages.join("nv.yaml"), spec.replace("X", "nv")).unwrap();
        std::fs::write(packages.join("broken.yml"), "environments: {oops\n").unwrap();

        let server = server_over(&packages, None);
        let json = tool_json(
            &server
                .selfie_dotfiles_deploy(Parameters(DeployParam {
                    name: Some("good".to_string()),
                    dry_run: true,
                    auto_accept: false,
                }))
                .await
                .unwrap(),
        );

        assert_eq!(
            row_types(&json),
            ["dotfile_skipped", "warning", "warning"],
            "got: {json}"
        );
        let subject = "for an entry deploying to a target this run deploys";
        let unchecked: Vec<String> = warnings(&json)
            .into_iter()
            .filter(|message| message.starts_with("Could not check"))
            .collect();
        assert_eq!(
            unchecked,
            [
                format!(
                    "Could not check packages/nv.yaml and packages/nv.yml {subject}: they all \
                     claim the name 'nv', so none of them is used"
                ),
                format!("Could not check packages/broken.yml {subject}: it could not be loaded"),
            ],
            "got: {json}"
        );
    }

    // The listing's `error` for a refused entry keeps the full sentence, anchor
    // advice included: an assistant has room for it and needs the remedy.
    #[tokio::test]
    async fn the_list_tool_gives_a_shadowing_key_s_advice() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(
            packages.join("anchor.yml"),
            "name: anchor\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"a.conf\"\n    target: \"~/.a.conf\"\n    _target: \"x\"\n",
        )
        .unwrap();

        let server = server_over(&packages, None);
        let json = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());

        assert!(
            json.to_string().contains("Anchors are legal here"),
            "got: {json}"
        );
    }

    // A refused spec is a gap, so the listing is a successful call with status
    // 'found', and the readable package is still listed.
    #[tokio::test]
    async fn the_list_tool_is_found_when_it_refused_a_spec() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(
            packages.join("noenv.yml"),
            "name: noenv\ndotfiles:\n  - source: a.conf\n    target: ~/.a.conf\n",
        )
        .unwrap();
        std::fs::write(
            packages.join("bat.yml"),
            "name: bat\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
             - source: b.conf\n    target: ~/.b.conf\n",
        )
        .unwrap();

        let server = server_over(&packages, None);
        let json = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());

        assert_eq!(json["result"]["status"], "found", "{json}");
        assert_eq!(json["result"]["outcome"], "found", "{json}");
        assert_eq!(
            json["result"]["unanswered"][0]["package"], "noenv",
            "{json}"
        );
        assert_eq!(json["result"]["unanswered"][0]["kind"], "refused", "{json}");
        assert!(json.to_string().contains("\"bat\""), "{json}");
    }

    // A spec that does not parse is as unread as a refused one.
    #[tokio::test]
    async fn the_list_tool_is_found_when_a_spec_does_not_parse() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(packages.join("broken.yml"), "name: [unterminated\n").unwrap();

        let server = server_over(&packages, None);
        let json = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());

        assert_eq!(json["result"]["status"], "found", "{json}");
        assert_eq!(
            json["result"]["unanswered"][0]["package"], "broken",
            "{json}"
        );
        assert_eq!(
            json["result"]["unanswered"][0]["kind"], "unloadable",
            "{json}"
        );
    }

    // The server reads the dotfiles directory on each call, not once at startup.
    #[tokio::test]
    async fn the_list_tool_reads_a_dotfiles_directory_created_after_startup() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();

        let server = server_over(&packages, None);
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(
            dotfiles.join("vim.yml"),
            "name: vim\ndotfiles:\n  - source: vim/vimrc\n    target: ~/.vimrc\n",
        )
        .unwrap();

        let json = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());

        let list = json["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["type"] == "dotfile_list")
            .unwrap_or_else(|| panic!("no dotfile_list row in {json}"));
        assert!(
            list["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["package"] == "vim"),
            "got: {list}"
        );
    }

    // The environments are written in neither name order nor current-first
    // order, and `test` is the environment the server is configured as.
    #[tokio::test]
    async fn every_listing_tool_names_the_current_environment_first_then_the_rest_by_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let environment = |name: &str| {
            format!(
                "  {name}:\n    install: \"true\"\n    dotfiles:\n      \
                 - source: {name}\n        target: ~/{name}\n"
            )
        };
        std::fs::write(
            packages.join("tool.yml"),
            format!(
                "name: tool\nenvironments:\n{}{}{}",
                environment("zed"),
                environment("test"),
                environment("arch")
            ),
        )
        .unwrap();
        let server = server_over(&packages, None);
        let expected = serde_json::json!(["test", "arch", "zed"]);
        let row = |json: &serde_json::Value, kind: &str| {
            json["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["type"] == kind)
                .unwrap_or_else(|| panic!("no {kind} row in {json}"))
                .clone()
        };
        let environments = |json: &serde_json::Value| {
            json["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row.get("environments").cloned())
                .collect::<Vec<_>>()
        };

        let specs = tool_json(&server.spec_list(no_params()).await.unwrap());
        assert_eq!(
            environments(&specs),
            std::slice::from_ref(&expected),
            "{specs}"
        );

        let params: ListParam =
            serde_json::from_value(serde_json::json!({ "all_environments": true })).unwrap();
        let listed = tool_json(&server.package_list(Parameters(params)).await.unwrap());
        assert_eq!(
            environments(&listed),
            std::slice::from_ref(&expected),
            "{listed}"
        );

        let params: PackageNameParam =
            serde_json::from_value(serde_json::json!({ "package": "tool" })).unwrap();
        let info = tool_json(&server.spec_info(Parameters(params)).await.unwrap());
        assert_eq!(
            environments(&info),
            std::slice::from_ref(&expected),
            "{info}"
        );

        let dotfiles = tool_json(&server.selfie_dotfiles_list(every_spec()).await.unwrap());
        let scopes: Vec<_> = row(&dotfiles, "dotfile_list")["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["environment"].clone())
            .collect();
        assert_eq!(serde_json::json!(scopes), expected, "{dotfiles}");
    }
}
