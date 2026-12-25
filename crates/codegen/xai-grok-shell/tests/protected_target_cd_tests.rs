use agent_client_protocol as acp;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use xai_grok_workspace::permission::types::RequestPathContext;
use xai_grok_workspace::permission::{
    AccessKind, ClassifierVerdict, ClientType, Decision, FixedClassifier, PermissionRequest,
    spawn_permission_manager_with_pin,
};

#[tokio::test(flavor = "current_thread")]
async fn literal_cd_into_workspace_reaches_auto_review_while_sensitive_and_dynamic_cd_still_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = tempfile::tempdir().unwrap();
            let ws = tmp.path().join("lab-hardone-prong");
            std::fs::create_dir_all(ws.join("logs")).unwrap();
            std::fs::create_dir_all(ws.join("work/scripts")).unwrap();
            let abs_ws = xai_grok_paths::AbsPathBuf::new(ws.clone()).unwrap();

            let (gw_tx, mut gw_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let gw = xai_acp_lib::AcpAgentGatewaySender::new(gw_tx);
            let prompts = Arc::new(AtomicUsize::new(0));
            let prompts_bg = Arc::clone(&prompts);
            tokio::task::spawn_local(async move {
                while let Some(msg) = gw_rx.recv().await {
                    if let xai_acp_lib::AcpClientMessage::RequestPermission(req) = msg {
                        prompts_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = req.response_tx.send(Ok(acp::RequestPermissionResponse::new(
                            acp::RequestPermissionOutcome::Cancelled,
                        )));
                    }
                }
            });

            let (perms, _events_rx) = spawn_permission_manager_with_pin(
                acp::SessionId::new("sess-cd-test"),
                gw,
                abs_ws,
                ClientType::GrokPager,
                None,
                vec![],
                vec![],
                false,
                None,
                false,
                None,
                None,
            );
            perms.set_auto_mode(true);
            perms.set_classifier_with_side_query(
                Arc::new(FixedClassifier(ClassifierVerdict::Allow)),
                true,
            );

            let check = |cmd: String| {
                let perms = perms.clone();
                let ws = ws.clone();
                async move {
                    let update = acp::ToolCallUpdate::new(
                        acp::ToolCallId::new("tc-1"),
                        acp::ToolCallUpdateFields::new(),
                    );
                    perms
                        .request(PermissionRequest {
                            path_context: Some(RequestPathContext {
                                real_cwd: ws,
                                display_cwd: None,
                            }),
                            session_id: Some("sess-cd-test".to_string()),
                            ..PermissionRequest::new(AccessKind::Bash(cmd), update)
                        })
                        .await
                        .decision
                }
            };

            let ws_str = ws.display().to_string();

            // 1. Literal `cd <workspace>` + relative writes -> must reach Auto-review and Allow (0 prompts!)
            for safe_cmd in [
                format!(
                    "cd {ws_str} && cat >> logs/worklog.md <<'EOF'\n- Implemented `code/solution.py`\nEOF\necho ok"
                ),
                format!("cd {ws_str} && sed -i 's/a/b/' work/scripts/a.py"),
                "cd work/scripts && mkdir -p out && touch out/a.txt".to_string(),
            ] {
                let d = check(safe_cmd.clone()).await;
                assert_eq!(d, Decision::Allow, "should auto-allow via classifier: {safe_cmd}");
            }
            assert_eq!(prompts.load(Ordering::SeqCst), 0);

            // 2. Sensitive literal `cd` targets & dynamic/non-literal `cd` -> must still prompt user!
            let sensitive_cmds = [
                "cd /etc && touch hosts",
                "cd .git/hooks && touch pre-commit",
                "cd /home/user/.ssh && cat >> config",
                "cd $DIR && touch foo",
                "cd && touch .bashrc",
                "cd - && touch foo",
                "cd ~/.ssh && touch config",
                "pushd /etc && touch hosts",
                "CDPATH=/etc cd init.d && touch evil",
            ];
            for (idx, cmd) in sensitive_cmds.iter().enumerate() {
                let d = check((*cmd).to_string()).await;
                assert!(
                    !matches!(d, Decision::Allow),
                    "sensitive/dynamic cd must NOT auto-allow: {cmd}"
                );
                assert_eq!(
                    prompts.load(Ordering::SeqCst),
                    idx + 1,
                    "expected interactive prompt for: {cmd}"
                );
            }
        })
        .await;
}
