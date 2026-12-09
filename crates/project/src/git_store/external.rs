use super::*;
use git::repository::ExternalRepository;

impl GitStore {
    pub fn repository_discovery_state(&self) -> Option<&RepositoryDiscoveryState> {
        self.external_discovery
            .values()
            .find(|state| matches!(state, RepositoryDiscoveryState::Loading))
            .or_else(|| self.external_discovery.values().next())
    }

    pub fn retry_repository_discovery(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        if let GitStoreState::Remote {
            upstream_client,
            upstream_project_id,
            ..
        } = &self.state
        {
            if upstream_client.is_via_collab() {
                return Task::ready(Err(anyhow!(
                    "provider retry is unavailable in shared projects"
                )));
            }
            let client = upstream_client.clone();
            let project_id = *upstream_project_id;
            return cx.background_spawn(async move {
                client
                    .request(proto::RetryRepositoryDiscovery { project_id })
                    .await?;
                Ok(())
            });
        }

        let failed = self
            .external_discovery
            .iter()
            .filter_map(|(id, state)| {
                matches!(state, RepositoryDiscoveryState::Failed(_)).then_some(*id)
            })
            .collect::<Vec<_>>();
        for worktree_id in &failed {
            self.external_starts.remove(worktree_id);
        }
        self.start_external_providers(cx);
        for worktree_id in failed {
            if !self.external_starts.contains_key(&worktree_id) {
                self.set_repository_discovery(worktree_id, None, cx);
            }
        }
        Task::ready(Ok(()))
    }

    pub(super) async fn handle_retry_repository_discovery(
        this: Entity<Self>,
        _envelope: TypedEnvelope<proto::RetryRepositoryDiscovery>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        this.update(&mut cx, |this, cx| this.retry_repository_discovery(cx))
            .await?;
        Ok(proto::Ack {})
    }

    pub(super) fn discovery_update(
        project_id: u64,
        worktree_id: WorktreeId,
        state: Option<&RepositoryDiscoveryState>,
    ) -> proto::UpdateRepositoryDiscovery {
        proto::UpdateRepositoryDiscovery {
            project_id,
            worktree_id: worktree_id.to_proto(),
            loading: matches!(state, Some(RepositoryDiscoveryState::Loading)),
            error: match state {
                Some(RepositoryDiscoveryState::Failed(error)) => Some(error.to_string()),
                _ => None,
            },
        }
    }

    pub(super) fn set_repository_discovery(
        &mut self,
        worktree_id: WorktreeId,
        state: Option<RepositoryDiscoveryState>,
        cx: &mut Context<Self>,
    ) {
        if self.external_discovery.get(&worktree_id) == state.as_ref() {
            return;
        }
        if let Some((client, project_id)) = self.downstream_client() {
            let update = Self::discovery_update(project_id.to_proto(), worktree_id, state.as_ref());
            match &self.state {
                GitStoreState::Local {
                    downstream: Some(downstream),
                    ..
                } => {
                    // Keep completion behind the initial repository snapshot on the wire.
                    downstream
                        .updates_tx
                        .unbounded_send(DownstreamUpdate::UpdateRepositoryDiscovery(update))
                        .log_err();
                }
                _ if !client.is_via_collab() => {
                    client.send(update).log_err();
                }
                _ => {}
            }
        }
        if let Some(state) = state {
            self.external_discovery.insert(worktree_id, state);
        } else {
            self.external_discovery.remove(&worktree_id);
        }
        cx.emit(GitStoreEvent::RepositoryDiscoveryChanged);
        cx.notify();
    }

    pub(super) async fn handle_update_repository_discovery(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateRepositoryDiscovery>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, cx| {
            let update = envelope.payload;
            let worktree_id = WorktreeId::from_proto(update.worktree_id);
            // Discovery can precede the AddWorktree response that creates the client worktree.
            let state = if update.loading {
                Some(RepositoryDiscoveryState::Loading)
            } else {
                update
                    .error
                    .map(|error| RepositoryDiscoveryState::Failed(error.into()))
            };
            this.set_repository_discovery(worktree_id, state, cx);
        });
        Ok(())
    }

    pub(super) fn start_external_providers(&mut self, cx: &mut Context<Self>) {
        let GitStoreState::Local { fs, .. } = &self.state else {
            return;
        };
        let fs = fs.clone();
        let worktrees = self.worktree_store.read(cx).worktrees().collect::<Vec<_>>();
        for worktree in worktrees {
            let worktree = worktree.read(cx);
            let worktree_id = worktree.id();
            let root = worktree.abs_path();
            let settings = ProjectSettings::get(
                Some(SettingsLocation {
                    worktree_id,
                    path: RelPath::empty(),
                }),
                cx,
            );
            let Some(configuration) = settings.vcs_provider.clone() else {
                continue;
            };
            if !worktree.is_local() || self.external_starts.contains_key(&worktree_id) {
                continue;
            }
            let trusted = TrustedWorktrees::try_get_global(cx).is_some_and(|trusted| {
                trusted.update(cx, |trusted, cx| {
                    trusted.can_trust(&self.worktree_store, worktree_id, cx)
                })
            });
            if !trusted {
                continue;
            }
            let fs = fs.clone();
            self.set_repository_discovery(worktree_id, Some(RepositoryDiscoveryState::Loading), cx);
            let task = cx.spawn(async move |this, cx| {
                let timeout = Duration::from_millis(
                    configuration
                        .request_timeout_ms
                        .unwrap_or(30_000)
                        .clamp(100, 300_000),
                );
                let interval =
                    Duration::from_millis(configuration.poll_interval_ms.unwrap_or(2000).max(250));
                let client = async {
                    // Worktree scanning is asynchronous. Check ancestors before spawning
                    // the provider so global configuration cannot claim a Git workspace.
                    if has_git_ancestor(fs.as_ref(), &root).await? {
                        return Ok(None);
                    }
                    vcs_provider::Client::start(
                        &configuration.command,
                        &configuration.args,
                        &configuration.env,
                        &root,
                        timeout,
                    )
                    .await
                }
                .await;
                match client {
                    Ok(Some(client)) => {
                        let repository = this
                            .update(cx, |this, cx| {
                                if this
                                    .worktree_store
                                    .read(cx)
                                    .worktree_for_id(worktree_id, cx)
                                    .is_none()
                                {
                                    return None;
                                }
                                let trusted =
                                    TrustedWorktrees::try_get_global(cx).is_some_and(|trusted| {
                                        trusted.update(cx, |trusted, cx| {
                                            trusted.can_trust(&this.worktree_store, worktree_id, cx)
                                        })
                                    });
                                if trusted {
                                    this.register_external_repository(
                                        worktree_id,
                                        Arc::new(ExternalRepository::new(client)),
                                        fs,
                                        interval,
                                        cx,
                                    )
                                } else {
                                    None
                                }
                            })
                            .log_err()
                            .flatten();
                        if let Some(repository) = repository {
                            // Publish the initial snapshot before announcing that discovery finished.
                            repository
                                .update(cx, |repository, _| repository.barrier())
                                .await
                                .log_err();
                        }
                        this.update(cx, |this, cx| {
                            this.set_repository_discovery(worktree_id, None, cx)
                        })
                        .log_err();
                    }
                    Ok(None) => {
                        this.update(cx, |this, cx| {
                            this.set_repository_discovery(worktree_id, None, cx)
                        })
                        .log_err();
                    }
                    Err(error) => {
                        log::error!("VCS provider for {}: {error:#}", root.display());
                        this.update(cx, |this, cx| {
                            this.set_repository_discovery(
                                worktree_id,
                                Some(RepositoryDiscoveryState::Failed(
                                    format!("{error:#}").into(),
                                )),
                                cx,
                            );
                        })
                        .log_err();
                    }
                }
            });
            self.external_starts.insert(worktree_id, task);
        }
    }

    fn register_external_repository(
        &mut self,
        worktree_id: WorktreeId,
        backend: Arc<ExternalRepository>,
        fs: Arc<dyn Fs>,
        interval: Duration,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Repository>> {
        let GitStoreState::Local {
            next_repository_id,
            downstream,
            ..
        } = &self.state
        else {
            return None;
        };
        let updates_tx = downstream
            .as_ref()
            .map(|downstream| downstream.updates_tx.clone());
        let id = RepositoryId(next_repository_id.fetch_add(1, atomic::Ordering::Release));
        let root: Arc<Path> = backend.path().into();
        // A native repository may have appeared while provider discovery was running.
        if self.repositories.values().any(|repository| {
            let repository = repository.read(cx);
            repository.external_backend.is_none()
                && root.starts_with(&repository.work_directory_abs_path)
        }) {
            return None;
        }
        let git_store = cx.weak_entity();
        let object_read_limiter = self.object_read_limiter.clone();
        let repository = cx.new(|cx| {
            Repository::external(
                id,
                root,
                backend,
                fs,
                interval,
                git_store,
                object_read_limiter,
                updates_tx,
                cx,
            )
        });
        self._subscriptions
            .push(cx.subscribe(&repository, Self::on_repository_event));
        self._subscriptions
            .push(cx.subscribe(&repository, Self::on_jobs_updated));
        self.repositories.insert(id, repository.clone());
        self.update_diff_operations_for_repository(id, cx);
        self.worktree_ids
            .insert(id, HashSet::from_iter([worktree_id]));
        cx.emit(GitStoreEvent::RepositoryAdded);
        self.refresh_diff_base_for_repo(id, cx);
        if self.active_repo_id.is_none() {
            self.active_repo_id = Some(id);
            cx.emit(GitStoreEvent::ActiveRepositoryChanged(Some(id)));
        }
        Some(repository)
    }

    pub(super) fn prefer_native_repository(
        &mut self,
        worktree_id: WorktreeId,
        cx: &mut Context<Self>,
    ) {
        self.external_starts.remove(&worktree_id);
        self.set_repository_discovery(worktree_id, None, cx);
        let removed = self
            .repositories
            .iter()
            .filter_map(|(id, repository)| {
                (repository.read(cx).external_backend.is_some()
                    && self
                        .worktree_ids
                        .get(id)
                        .is_some_and(|ids| ids.contains(&worktree_id)))
                .then_some(*id)
            })
            .collect::<Vec<_>>();
        for id in removed {
            if let Some(repository) = self.repositories.remove(&id) {
                repository.update(cx, |repository, _| repository.stop_external_provider());
            }
            self.worktree_ids.remove(&id);
            self.display_diffs.remove(&id);
            if let GitStoreState::Local {
                downstream: Some(downstream),
                ..
            } = &self.state
            {
                downstream
                    .updates_tx
                    .unbounded_send(DownstreamUpdate::RemoveRepository(id))
                    .log_err();
            }
            cx.emit(GitStoreEvent::RepositoryRemoved(id));
            if self.active_repo_id == Some(id) {
                self.active_repo_id = None;
                cx.emit(GitStoreEvent::ActiveRepositoryChanged(None));
            }
        }
    }

    pub(super) fn update_diff_operations_for_repository(
        &self,
        id: RepositoryId,
        cx: &mut Context<Self>,
    ) {
        let Some(repository) = self.repositories.get(&id) else {
            return;
        };
        let read_only = repository.read(cx).is_read_only();
        if let Some(project) = self.project.clone() {
            for (buffer_id, state) in &self.diffs {
                if !self
                    .repository_and_path_for_buffer_id(*buffer_id, cx)
                    .is_some_and(|(repository, _)| repository.read(cx).id == id)
                {
                    continue;
                }
                let state = state.read(cx);
                for (diff, kind) in [
                    (state.unstaged_diff(), DiffKind::Unstaged),
                    (state.staged_diff(), DiffKind::Staged),
                    (state.uncommitted_diff(), DiffKind::Uncommitted),
                ] {
                    if let Some(diff) = diff {
                        diff.update(cx, |diff, _| {
                            diff.set_operations(Arc::new(GitDiffOperations {
                                project: project.clone(),
                                kind,
                                read_only,
                            }))
                        });
                    }
                }
            }
        }
    }
}

impl Repository {
    fn external(
        id: RepositoryId,
        root: Arc<Path>,
        backend: Arc<ExternalRepository>,
        fs: Arc<dyn Fs>,
        interval: Duration,
        git_store: WeakEntity<GitStore>,
        object_read_limiter: Arc<Semaphore>,
        updates_tx: Option<mpsc::UnboundedSender<DownstreamUpdate>>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Metadata paths are inert placeholders for the existing snapshot type. No
        // filesystem repository is opened; every VCS operation goes through the backend.
        let mut snapshot = RepositorySnapshot::empty(
            id,
            root.clone(),
            Some(root.clone()),
            Some(root.clone()),
            Some(root),
            PathStyle::local(),
        );
        snapshot.is_read_only = true;
        snapshot.capabilities = backend.capabilities();
        let state = LocalRepositoryState {
            backend: backend.clone(),
            fs,
            environment: Arc::default(),
        };
        let worker_state = Task::ready(Ok(state.clone())).shared();
        let (job_sender, worker_task) = Self::spawn_local_git_worker(worker_state, cx);
        let mut repository = Self {
            this: cx.weak_entity(),
            git_store,
            object_read_limiter,
            snapshot,
            external_backend: Some(backend.clone()),
            _provider_task: Task::ready(()),
            unshallow_state: UnshallowState::default(),
            pending_ops: Default::default(),
            repository_state: Task::ready(Ok(RepositoryState::Local(state))).shared(),
            _worker_task: worker_task,
            commit_message_buffer: None,
            askpass_delegates: Default::default(),
            paths_needing_status_update: Default::default(),
            latest_askpass_id: 0,
            job_sender,
            job_id: 0,
            pending_diff_base_loads: Default::default(),
            active_jobs: Default::default(),
            job_debug_queue: job_debug_queue::GitJobDebugQueue::new(),
            initial_graph_data: Default::default(),
            commit_data: Default::default(),
            commit_data_handler: CommitDataHandlerState::Closed,
            auto_fetch: AutoFetchState::default(),
        };
        repository.schedule_scan(updates_tx, cx);
        repository._provider_task = cx.spawn(async move |this, cx| {
            let mut previous_snapshot = backend.client.snapshot().snapshot;
            let mut previous_references = backend.client.snapshot().references;
            let mut previous_error = None;
            loop {
                cx.background_executor().timer(interval).await;
                if !backend.is_trusted() {
                    break;
                }
                let result = backend.refresh().await;
                let error = result.as_ref().err().map(ToString::to_string);
                let current = backend.client.snapshot();
                let references_changed = current.references != previous_references;
                previous_references = current.references;
                let snapshot = current.snapshot;
                if snapshot != previous_snapshot || error != previous_error {
                    if let Some(error) = &error {
                        log::error!("VCS provider: {error}");
                    }
                    if this
                        .update(cx, |this, cx| {
                            let updates_tx =
                                this.git_store.upgrade().and_then(|store| {
                                    match &store.read(cx).state {
                                        GitStoreState::Local {
                                            downstream: Some(downstream),
                                            ..
                                        } => Some(downstream.updates_tx.clone()),
                                        _ => None,
                                    }
                                });
                            if references_changed {
                                this.snapshot.references_version = Some(snapshot.clone());
                                this.initial_graph_data.clear();
                                cx.emit(RepositoryEvent::BranchListChanged);
                            }
                            this.schedule_scan(updates_tx, cx);
                            if result.is_ok() {
                                this.reload_buffer_diff_bases(cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                    previous_snapshot = snapshot;
                    previous_error = error;
                }
            }
        });
        cx.subscribe_self(Self::handle_subscribe_self).detach();
        repository
    }

    pub fn supports(&self, feature: git::repository::RepositoryCapabilities) -> bool {
        self.snapshot.capabilities.contains(feature)
    }

    pub fn is_read_only(&self) -> bool {
        self.snapshot.is_read_only
    }

    pub(super) fn stop_external_provider(&mut self) {
        if let Some(backend) = &self.external_backend {
            self._provider_task = Task::ready(());
            backend.set_trusted(false);
        }
    }
}

async fn has_git_ancestor(fs: &dyn Fs, root: &Path) -> Result<bool> {
    let root = fs.canonicalize(root).await?;
    for ancestor in root.ancestors() {
        if fs.is_git_repository(&ancestor.join(".git")).await {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{BorrowAppContext as _, TestAppContext};
    use serde_json::json;
    use util::rel_path::rel_path;

    #[gpui::test]
    async fn native_git_takes_precedence_over_global_provider(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            crate::trusted_worktrees::init(Default::default(), cx);
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings
                    .set_user_settings(
                        &json!({
                            "session": {"trust_all_worktrees": true},
                            "vcs_provider": {"command": "/missing/provider-must-not-run"}
                        })
                        .to_string(),
                        cx,
                    )
                    .unwrap();
            });
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/repositories",
            json!({
                "git": {".git": {"worktrees": {"linked": {}}}, "src": {"file.txt": "working\n"}},
                "linked": {".git": "gitdir: ../git/.git/worktrees/linked\n"},
                "plain": {}
            }),
        )
        .await;
        assert!(
            has_git_ancestor(fs.as_ref(), Path::new("/repositories/git"))
                .await
                .unwrap()
        );
        assert!(
            has_git_ancestor(fs.as_ref(), Path::new("/repositories/git/src"))
                .await
                .unwrap()
        );
        assert!(
            has_git_ancestor(fs.as_ref(), Path::new("/repositories/linked"))
                .await
                .unwrap()
        );
        assert!(
            !has_git_ancestor(fs.as_ref(), Path::new("/repositories/plain"))
                .await
                .unwrap()
        );
        for scope in ["/repositories/git", "/repositories/git/src"] {
            let project = Project::test(fs.clone(), [Path::new(scope)], cx).await;
            cx.run_until_parked();
            project.read_with(cx, |project, cx| {
                let store = project.git_store().read(cx);
                assert!(store.repository_discovery_state().is_none());
                let repository = store.active_repository().unwrap().read(cx);
                assert!(!repository.is_read_only());
                assert!(repository.external_backend.is_none());
                assert_eq!(
                    repository.work_directory_abs_path.as_ref(),
                    Path::new("/repositories/git")
                );
            });
        }
    }

    #[gpui::test]
    async fn declined_provider_allows_git_initialization(cx: &mut TestAppContext) {
        use gpui::BorrowAppContext as _;
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            crate::trusted_worktrees::init(Default::default(), cx);
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings.set_user_settings(&json!({
                    "session": {"trust_all_worktrees": true},
                    "vcs_provider": {
                        "command": "python3",
                        "args": [Path::new(env!("CARGO_MANIFEST_DIR")).join("../vcs_provider/tests/mock_provider.py"), "decline"]
                    }
                }).to_string(), cx).unwrap();
            });
        });
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(&root, json!({"file.txt": "working\n"}))
            .await;
        let project = Project::test(fs.clone(), [root.as_path()], cx).await;
        let store = project.read_with(cx, |project, _| project.git_store().clone());
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let completed = futures::future::select(
            store
                .condition(cx, |store, _| {
                    store.external_starts.contains_key(&worktree_id)
                        && store.repository_discovery_state().is_none()
                })
                .boxed_local(),
            cx.executor().timer(Duration::from_secs(5)).boxed(),
        )
        .await;
        assert!(
            matches!(completed, futures::future::Either::Left(_)),
            "discovery timed out"
        );
        store.read_with(cx, |store, _| assert!(store.repositories.is_empty()));
        store
            .read_with(cx, |store, cx| {
                store.git_init(root.clone().into(), "main".into(), cx)
            })
            .await
            .unwrap();
        assert!(fs.metadata(&root.join(".git")).await.unwrap().is_some());
    }

    #[gpui::test]
    async fn external_provider_requires_trust_and_restarts(cx: &mut TestAppContext) {
        use gpui::BorrowAppContext as _;
        cx.executor().allow_parking();
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            crate::trusted_worktrees::init(Default::default(), cx);
        });
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(root, json!({"hello.txt":"working\n"})).await;
        let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
        let (store, worktree_store, worktree_id, trusted) = project.read_with(cx, |project, cx| {
            (
                project.git_store().clone(),
                project.worktree_store(),
                project.worktrees(cx).next().unwrap().read(cx).id(),
                TrustedWorktrees::try_get_global(cx).unwrap(),
            )
        });
        trusted.update(cx, |trusted, cx| {
            trusted.restrict(
                worktree_store.downgrade(),
                HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                cx,
            )
        });
        let configuration = json!({"vcs_provider": {"command":"python3", "args":[root.join("../vcs_provider/tests/mock_provider.py"), "text"], "poll_interval_ms":60000}}).to_string();
        cx.update(|cx| {
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings.set_user_settings(&configuration, cx).unwrap();
            })
        });
        cx.executor().run_until_parked();
        store.read_with(cx, |store, cx| {
            assert!(store.external_starts.is_empty());
            assert!(store.repositories.is_empty());
            assert!(
                ProjectSettings::get(
                    Some(SettingsLocation {
                        worktree_id,
                        path: RelPath::empty()
                    }),
                    cx
                )
                .vcs_provider
                .is_some()
            );
        });
        assert!(
            store
                .read_with(cx, |store, cx| store.git_init(
                    root.into(),
                    "main".into(),
                    cx
                ))
                .await
                .is_err()
        );
        for _ in 0..2 {
            let (sender, receiver) = oneshot::channel();
            let mut sender = Some(sender);
            let _subscription = project.update(cx, |_, cx| {
                cx.subscribe(&store, move |_, _, event, _| {
                    if matches!(event, GitStoreEvent::RepositoryAdded)
                        && let Some(sender) = sender.take()
                    {
                        sender.send(()).unwrap();
                    }
                })
            });
            trusted.update(cx, |trusted, cx| {
                trusted.trust(
                    &worktree_store,
                    HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                    cx,
                )
            });
            let completed = futures::future::select(
                receiver,
                cx.executor().timer(Duration::from_secs(5)).boxed(),
            )
            .await;
            assert!(
                matches!(completed, futures::future::Either::Left((Ok(()), _))),
                "provider discovery timed out"
            );
            let repository = store.read_with(cx, |store, cx| {
                assert_eq!(store.repositories.len(), 1);
                let repository = store.active_repository().unwrap();
                assert!(repository.read(cx).is_trusted());
                assert!(repository.read(cx).is_read_only());
                repository
            });
            trusted.update(cx, |trusted, cx| {
                trusted.restrict(
                    worktree_store.downgrade(),
                    HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                    cx,
                )
            });
            cx.executor().run_until_parked();
            assert!(!repository.read_with(cx, |repository, _| repository.is_trusted()));
            store.read_with(cx, |store, _| {
                assert!(store.repositories.is_empty());
                assert!(store.external_starts.is_empty());
            });
        }
        assert!(fs.metadata(&root.join(".git")).await.unwrap().is_none());
    }

    #[gpui::test]
    async fn external_provider_drives_native_status_and_read_only_diffs(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
        });
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let refreshed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider_refreshed = refreshed.clone();
        let client = vcs_provider::Client::mock(
            vcs_provider::RepositoryInfo { id: "mock".into(), root: root.to_string_lossy().into_owned(), label: "Mock VCS".into() },
            serde_json::from_value(json!({"snapshot":"1", "revision":"revision", "branch":"main", "changes":[{"path":"hello.txt", "status":"modified", "stagedStatus":"modified"}]})).unwrap(),
            move |method, parameters| match method {
                "repository/status" => Ok(json!({"snapshot": if provider_refreshed.load(atomic::Ordering::Acquire) { "2" } else { "1" }, "revision":"revision", "branch":"main", "changes":[{"path":"hello.txt", "status":"modified", "stagedStatus":"modified"}]})),
                "repository/comparison" => Ok(parameters["paths"].as_array().unwrap().iter().map(|path| json!({"path":path, "base": if parameters["snapshot"] == "2" { "base-2" } else { "base" }, "index":"index"})).collect()),
                "repository/readContent" => Ok(json!({"encoding":"base64", "data": if parameters["content"] == "base-2" { "dXBkYXRlZAo=" } else if parameters["content"] == "base" { "YmFzZQo=" } else { "aW5kZXgK" }})),
                _ => bail!("unexpected mock method: {method}"),
            }
        ).unwrap();
        let backend = Arc::new(ExternalRepository::new(client));
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            root,
            json!({"hello.txt": "working copy\n", "new.txt": "new\n", "clean.txt": "base\n"}),
        )
        .await;
        let project = Project::test(fs.clone(), [root], cx).await;
        let (git_store, worktree_id) = project.read_with(cx, |project, cx| {
            (
                project.git_store().clone(),
                project.worktrees(cx).next().unwrap().read(cx).id(),
            )
        });
        git_store.update(cx, |store, cx| {
            store.register_external_repository(
                worktree_id,
                backend.clone(),
                fs.clone(),
                Duration::from_secs(60),
                cx,
            )
        });
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let repository = git_store.read_with(cx, |store, cx| {
            let (repository, path) = store
                .repository_and_path_for_project_path(
                    &ProjectPath {
                        worktree_id,
                        path: rel_path("hello.txt").into(),
                    },
                    cx,
                )
                .unwrap();
            assert_eq!(
                repository.read(cx).status_for_path(&path).unwrap().status,
                FileStatus::Tracked(TrackedStatus {
                    index_status: StatusCode::Modified,
                    worktree_status: StatusCode::Modified
                })
            );
            assert!(repository.read(cx).is_read_only());
            assert!(repository.read(cx).is_trusted());
            repository
        });
        fs.insert_tree(root, json!({"scanned.txt": "new file\n"}))
            .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();
        repository.read_with(cx, |repository, _| {
            let jobs = repository.job_debug_queue().to_debug_value();
            assert!(
                !jobs["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|job| job["description"] == "paths_changed")
            );
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("hello.txt")), cx)
            })
            .await
            .unwrap();
        let diff = project
            .update(cx, |project, cx| {
                project.open_uncommitted_diff(buffer.clone(), cx)
            })
            .await
            .unwrap();
        diff.read_with(cx, |diff, cx| {
            assert_eq!(diff.snapshot(cx).base_text().text(), "base\n");
            let operations = diff.operations().unwrap();
            assert!(!operations.supports_staging());
            assert!(!operations.supports_unstaging());
            assert!(!operations.supports_restore());
        });
        refreshed.store(true, atomic::Ordering::Release);
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.executor().run_until_parked();
        repository
            .update(cx, |repository, _| repository.barrier())
            .await
            .unwrap();
        cx.executor().run_until_parked();
        diff.read_with(cx, |diff, cx| {
            assert_eq!(diff.snapshot(cx).base_text().text(), "updated\n")
        });
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "editable\n")], None, cx)
        });
        assert!(buffer.read_with(cx, |buffer, _| buffer.text().starts_with("editable\n")));
        assert!(
            repository
                .update(cx, |repository, cx| repository.stage_all(cx))
                .await
                .is_err()
        );
        let ignore_write = repository.update(cx, |repository, _| {
            repository.add_path_to_gitignore(&git::repository::repo_path("hello.txt"), false)
        });
        assert!(ignore_write.await.unwrap().is_err());
        assert!(
            repository
                .read_with(cx, |repository, cx| repository
                    .show_commit("revision".into(), cx))
                .await
                .is_err()
        );
        assert!(
            repository
                .read_with(cx, |repository, cx| repository.load_commit_diff(
                    "revision".into(),
                    false,
                    cx
                ))
                .await
                .is_err()
        );
        assert!(smol::block_on(backend.stage_paths(Vec::new(), Arc::default())).is_err());
        // Native discovery must also win when Git metadata appears after a
        // provider has already registered the workspace.
        fs.insert_tree(root, json!({".git": {}})).await;
        cx.run_until_parked();
        git_store.read_with(cx, |store, cx| {
            assert_eq!(store.repositories.len(), 1);
            let native = store.active_repository().unwrap();
            assert_ne!(native.entity_id(), repository.entity_id());
            assert!(!native.read(cx).is_read_only());
            assert!(native.read(cx).external_backend.is_none());
        });
        assert!(!repository.read_with(cx, |repository, _| repository.is_trusted()));
        assert!(smol::block_on(backend.refresh()).is_err());
    }
}
