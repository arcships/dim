package main

import (
	"os/exec"
	"slices"
)

type mobileControl struct {
	capability    string
	native        []string
	restricted    bool
	requiresInput bool
}

var mobileControls = []mobileControl{
	{capability: sourceReviewCapability, native: []string{"session.workspace.summaries"}},
	{capability: mobileGitStatusCapability, native: []string{"session.methods"}},
	{capability: mobileWorkspaceReviewCapability, native: []string{"session.methods", mobileWorktreeListMethod}},
	{capability: mobileInputResumeCapability, native: []string{"session.create.launchId"}, requiresInput: true},
	{mobileModelSelectCapability, []string{mobileModelQuery, mobileNativeModelGet, mobileNativeModelUpdate}, false, true},
	{mobileEffortCapability, []string{mobileModelQuery, mobileNativeModelGet, mobileNativeModelUpdate, "session.model.update.expectedModel"}, false, true},
	{mobileCancelCapability, []string{mobileNativeStop}, false, true},
	{mobileSteerCapability, []string{"session.submit", "session.input_lookup"}, false, true},
	{mobileContextUsageCapability, []string{mobileNativeModelGet, "session.methods"}, true, true},
	{mobilePermissionPresetCapability, []string{mobileModelQuery, mobileNativePermissionGet}, true, true},
	{mobilePermissionUpdateCapability, []string{mobileModelQuery, mobileNativePermissionGet, mobileNativePermissionUpdate}, false, true},
	{mobileGoalCapability, []string{mobileModelQuery, "session.methods"}, false, true},
	{capability: mobileArtifactCapability, restricted: true},
	{capability: mobileWorktreeGroupCapability, native: []string{mobileWorktreeListMethod, "session.catalog.workspaces"}, restricted: true},
	{capability: mobileCatalogMergeCapability, restricted: true},
	{capability: mobileAttachmentCapability, native: []string{mobileNativeUploadMethod, "session.methods"}, requiresInput: true},
	{capability: mobileApprovalCapability, native: []string{"session.history"}, requiresInput: true},
	{capability: mobileHistoryResumeCapability, native: []string{"session.history"}, restricted: true},
	{capability: mobileQuestionCapability, native: []string{"session.methods"}, requiresInput: true},
	{capability: mobileForkCapability, native: []string{"session.fork", mobileForkResolve}, requiresInput: true},
	{capability: mobileForkAnchorCapability, native: []string{"session.fork", mobileForkResolve}, requiresInput: true},
	{capability: mobileCreatePreferencesCapability, native: []string{"session.create", mobileModelQuery}, requiresInput: true},
	{capability: mobileCreateWorktreeCapability, native: []string{"session.create.worktree", mobileWorktreeListMethod, "session.catalog.workspaces"}, requiresInput: true},
	{capability: mobileSessionToolsCapability, native: []string{"session.methods"}, requiresInput: true},
	{capability: mobileAttentionCapability, native: []string{"session.attention.list"}},
	{capability: mobileDirectoriesCapability, native: []string{"workspace.files.directories"}},
}

func negotiateMobileControls(request, features []string, policy *accountIOSPolicy, input bool) []string {
	var negotiated []string
	for _, control := range mobileControls {
		store := policy != nil && policy.Name == iosStorePolicy
		storeControl := store && (control.capability == mobileAttachmentCapability || control.capability == mobileApprovalCapability || control.capability == mobileInputResumeCapability)
		if (policy != nil && !control.restricted && !storeControl) || (control.requiresInput && !input) || !slices.Contains(request, control.capability) {
			continue
		}
		if control.capability == sourceReviewCapability {
			_, gh := exec.LookPath("gh")
			_, glab := exec.LookPath("glab")
			if gh != nil && glab != nil {
				continue
			}
		}
		if control.capability == mobileForkAnchorCapability && !slices.Contains(request, mobileForkCapability) {
			continue
		}
		if control.capability == mobileEffortCapability && !slices.Contains(request, mobileModelSelectCapability) {
			continue
		}
		if control.capability == mobileCreateWorktreeCapability && !slices.Contains(request, mobileWorktreeGroupCapability) {
			continue
		}
		ready := true
		if features != nil {
			for _, method := range control.native {
				if !slices.Contains(features, method) {
					ready = false
					break
				}
			}
		}
		if ready {
			negotiated = append(negotiated, control.capability)
		}
	}
	return negotiated
}
