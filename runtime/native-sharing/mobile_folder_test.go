package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
)

func folderTestRoot(t *testing.T) string {
	t.Helper()
	dir := "/tmp"
	switch runtime.GOOS {
	case "darwin":
		dir = "/Users/Shared"
	case "windows":
		dir = os.Getenv("PUBLIC")
	}
	path, err := os.MkdirTemp(dir, "dim-folder-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(path) })
	return path
}

func folderTestList(t *testing.T, request mobileInputTestRequest, root string) string {
	var p struct {
		Path string `json:"path"`
	}
	if request.Method != "workspace.files.directories" || json.Unmarshal(request.Params, &p) != nil ||
		(p.Path != root && !strings.HasPrefix(p.Path, root+string(filepath.Separator))) {
		t.Errorf("unexpected directory read: %s %s", request.Method, request.Params)
		return ""
	}
	rows, err := os.ReadDir(p.Path)
	if err != nil {
		return `{"code":-32000,"data":{"appError":"directory_failed"}}`
	}
	entries := []mobileFolderEntry{}
	for _, row := range rows {
		entries = append(entries, mobileFolderEntry{row.Name(), nativeMobileFolderPath(filepath.Join(p.Path, row.Name()))})
	}
	result, _ := json.Marshal(entries)
	return fmt.Sprintf(`{"path":%q,"directories":%s}`, nativeMobileFolderPath(p.Path), result)
}

func folderTestCall(b *mobileBusiness, method, params string) mobileResponse {
	return b.respond(context.Background(), mobileRequest{Version: "2.0", ID: json.RawMessage("1"), Method: method, Params: json.RawMessage(params)})
}

var folderControls = []string{mobileInputResumeCapability, mobileFolderListCapability, mobileFolderCreateCapability}

func TestMobileFolderPickerRequiresOrdinaryInputAndTheWholeRoute(t *testing.T) {
	features := []string{"session.create.launchId", mobileModelQuery, "workspace.files.directories"}
	for _, denied := range [][]string{
		negotiateMobileControls(folderControls, features, &accountIOSPolicy{Name: iosStorePolicy}, true),
		negotiateMobileControls(folderControls, features, nil, false),
		negotiateMobileControls(folderControls, features[:2], nil, true),
		negotiateMobileControls(folderControls[1:], features, nil, true),
		negotiateMobileControls(folderControls[:2], features, nil, true),
	} {
		if slices.Contains(denied, mobileFolderListCapability) || slices.Contains(denied, mobileFolderCreateCapability) {
			t.Fatalf("incomplete or restricted route offered folders: %v", denied)
		}
	}
	root := folderTestRoot(t)
	t.Setenv("HOME", root)
	t.Setenv("USERPROFILE", root)
	for _, name := range []string{"A", "B", "credentials", "keychains", ".ssh"} {
		if err := os.Mkdir(filepath.Join(root, name), 0700); err != nil {
			t.Fatal(err)
		}
	}
	paths := []string{filepath.Join(root, ".ssh"), filepath.Join(root, "credentials"), filepath.Join(root, "keychains"), filepath.Join(root, ".ssh", "child"), "relative"}
	if runtime.GOOS != "windows" {
		link := filepath.Join(root, "alias")
		if err := os.Symlink(filepath.Join(root, ".ssh"), link); err != nil {
			t.Fatal(err)
		}
		paths = append(paths, link)
	}
	store := newMobileInputStore(t.TempDir(), accountTicket{Generation: "g1"})
	b := inputTestBusiness(t, store, func(r mobileInputTestRequest) string { return folderTestList(t, r, root) })
	b.localEndpoint = "local"
	b.controls = negotiateMobileControls(folderControls, features, nil, true)
	page := func(params string) mobileFolderPage {
		res := folderTestCall(b, "workspace.directory.list", params)
		if res.Error != nil {
			t.Fatal(res.Error)
		}
		return res.Result.(mobileFolderPage)
	}
	first := page(`{"limit":1}`)
	if first.Root != root || len(first.Entries) != 1 || first.Entries[0].Name != "A" || !first.HasMore || first.NextCursor == "" {
		t.Fatalf("first page: %+v", first)
	}
	last := page(fmt.Sprintf(`{"path":%q,"limit":1,"cursor":%q}`, root, first.NextCursor))
	if last.HasMore || len(last.Entries) != 1 || last.Entries[0].Name != "B" {
		t.Fatalf("last page: %+v", last)
	}
	if folderTestCall(b, "workspace.directory.list", fmt.Sprintf(`{"path":%q,"limit":1,"cursor":%q}`, first.Entries[0].Path, first.NextCursor)).Error == nil {
		t.Fatal("cursor escaped its directory")
	}
	for _, path := range paths {
		if folderTestCall(b, "workspace.directory.list", fmt.Sprintf(`{"path":%q}`, path)).Error == nil ||
			folderTestCall(b, "workspace.create", fmt.Sprintf(`{"workspaceRoot":%q}`, path)).Error == nil {
			t.Fatalf("accepted unsafe path %q", path)
		}
	}
	offline := inputTestBusiness(t, store, func(mobileInputTestRequest) string { return "" })
	offline.localEndpoint, offline.controls = "offline", folderControls
	if folderTestCall(offline, "workspace.directory.list", "{}").Error == nil {
		t.Fatal("offline endpoint fell back to the local file system")
	}
	b.eligibility = &accountIOSEligibility{ClientPolicy: accountIOSPolicy{Name: iosStorePolicy}}
	if folderTestCall(b, "workspace.directory.list", "{}").Error == nil || folderTestCall(b, "workspace.create", fmt.Sprintf(`{"workspaceRoot":%q}`, root)).Error == nil {
		t.Fatal("restricted connection bypassed the picker gate")
	}
	b.eligibility = nil
	b.inputAuthorize = func(context.Context) error { return errors.New("revoked") }
	if folderTestCall(b, "workspace.directory.list", "{}").Error == nil {
		t.Fatal("revoked grant retained access")
	}
}

func TestMobileFolderFirstInputRecoversOneSubmission(t *testing.T) {
	for _, scenario := range []string{"plain", "attachment", "replace"} {
		t.Run(scenario, func(t *testing.T) {
			root := folderTestRoot(t)
			dir := filepath.Join(root, "selection")
			if err := os.Mkdir(dir, 0700); err != nil {
				t.Fatal(err)
			}
			ledger := t.TempDir()
			ticket := accountTicket{AccountID: "account", ComputerID: "computer", ClientDeviceID: "phone", AuthorizedClientID: "grant", Generation: "1"}
			var creates, imports, sends atomic.Int32
			var submission atomic.Value
			handle := func(r mobileInputTestRequest) string {
				switch r.Method {
				case "workspace.files.directories":
					return folderTestList(t, r, root)
				case "session.workspace.summaries":
					return `{"workspaces":[]}`
				case mobileModelQuery:
					return `{"models":[{"providerId":"provider","providerName":"Provider","model":{"id":"model","name":"Model"}}]}`
				case "session.create":
					var create v4MobileCreate
					if json.Unmarshal(r.Params, &create) != nil || create.Cwd != dir || create.LaunchID == "" || create.Model == nil || create.Model.Model != "model" || creates.Add(1) != 1 {
						t.Errorf("wrong native launch: %s", r.Params)
					}
					return `{"sessionId":"created"}`
				case "session.catalog":
					return fmt.Sprintf(`{"sessions":[{"sessionId":"created","cwd":%q,"createdAt":1720000000000,"updatedAt":1720000000000,"closed":false,"running":false,"pendingApprovalCount":0,"pendingQuestionCount":0}]}`, nativeMobileFolderPath(dir))
				case "worktree.list":
					return `{"worktrees":[]}`
				case "session.attach":
					return fmt.Sprintf(`{"sessionId":"created","cwd":%q,"defaultBranch":{"branchId":"main","sequence":0}}`, nativeMobileFolderPath(dir))
				case "session.branches":
					return `{"branches":[{"branchId":"main"}],"defaultBranchId":"main"}`
				case "session.history":
					return `{"events":[],"through":0,"nextAfter":0,"done":true}`
				case "session.methods":
					return attachmentMethods(t, r, "created")
				case "session.submit":
					var input v4MobileSubmit
					if json.Unmarshal(r.Params, &input) != nil || input.SessionID != "created" || input.BranchID != "main" || !input.RequireDefault || (scenario == "attachment") != (input.User != nil) || sends.Add(1) != 1 {
						t.Errorf("unexpected submission: %s", r.Params)
					}
					submission.Store(input.UUID)
					return ""
				case "session.input_lookup":
					var lookup v4MobileInputLookup
					if json.Unmarshal(r.Params, &lookup) != nil || lookup.UUID != submission.Load() {
						t.Errorf("lost original submission: %s", r.Params)
					}
					return fmt.Sprintf(`{"status":"accepted","event":{"id":"original","type":"input","name":"message","data":{"submission_id":%q}}}`, lookup.UUID)
				default:
					t.Errorf("unexpected native request %s", r.Method)
					return ""
				}
			}
			connect := func() *mobileBusiness {
				b := inputTestBusiness(t, newMobileInputStore(ledger, ticket), handle)
				b.localEndpoint, b.controls, b.active, b.modelQuery = "private-endpoint", folderControls, nil, true
				b.requireDefault = true
				b.directory.groupWorktrees = true
				b.attachments = &mobileAttachmentStore{ledger}
				b.fileImport = func(_ context.Context, header mobileNativeUploadHeader, _ io.Reader, _ func(context.Context) error) (mobileNativeFile, bool, error) {
					if header.SessionID != "created" || imports.Add(1) != 1 {
						t.Errorf("incorrect import: %v", header)
					}
					return mobileNativeFile{Path: "/native/file.txt"}, true, nil
				}
				return b
			}
			b := connect()
			selection := folderTestCall(b, "workspace.create", fmt.Sprintf(`{"workspaceRoot":%q,"includeWorkspaceRootPath":true,"includeDirectoryAvailability":true}`, dir))
			if selection.Error != nil {
				t.Fatal(selection.Error)
			}
			item := selection.Result.(mobileFolderSelection).Workspace
			if !item.DirectoryAvailable || item.RootPath != dir || item.RootLabel != "selection" || !validMobileWorkspaceHash(item.ID) || item.ID == item.RootHash || len(b.directory.workspace) != 0 || creates.Load() != 0 {
				t.Fatalf("selection created or exposed a route: %+v", item)
			}
			again := folderTestCall(connect(), "workspace.create", fmt.Sprintf(`{"workspaceRoot":%q}`, dir))
			if again.Error != nil || again.Result.(mobileFolderSelection).Workspace.ID != item.ID {
				t.Fatal("reselecting the same folder lost its draft reference")
			}
			models := fmt.Sprintf(`{"workspaceRootHash":%q}`, item.ID)
			if res := folderTestCall(connect(), "model.list", models); res.Error != nil || len(res.Result.(mobileModelList).Providers) != 1 {
				t.Fatalf("models: %+v", res)
			}
			other := connect()
			other.localEndpoint = "replacement"
			if folderTestCall(other, "model.list", models).Error == nil {
				t.Fatal("rebound to another execution endpoint")
			}
			ticket.Generation = "2"
			if folderTestCall(connect(), "model.list", models).Error == nil {
				t.Fatal("another grant inherited selection")
			}
			ticket.Generation = "1"
			attachments := ""
			if scenario != "plain" {
				data := []byte("file body")
				create := fmt.Sprintf(`"createSession":{"clientMessageId":%q,"workspaceRootHash":%q}`, fixtureInputID, item.ID)
				part := attachmentFrame(fixtureInputID, create, "file.txt", "text/plain", 0, data[:4], data, 0, false)
				if out, err := mobileAttachmentTestCall(t, b, part); err != nil || out.Complete || out.Offset != 4 {
					t.Fatalf("stage: %+v %+v", out, err)
				}
				ticket.Generation = "2"
				if _, err := mobileAttachmentTestCall(t, connect(), part); err == nil {
					t.Fatal("different grant resumed original upload")
				}
				ticket.Generation = "1"
				end := attachmentFrame(fixtureInputID, create, "file.txt", "text/plain", 0, data[4:], data, 4, true)
				out, err := mobileAttachmentTestCall(t, connect(), end)
				if err != nil || !out.Complete || imports.Load() != 0 {
					t.Fatalf("resume: %+v %+v", out, err)
				}
				attachments = fmt.Sprintf(`,"attachments":[{"uploadId":%q,"name":"file.txt","mediaType":"text/plain","size":%d}]`, out.ID, len(data))
				if scenario == "replace" {
					if err := os.Rename(dir, dir+"-previous"); err != nil {
						t.Fatal(err)
					}
					if err := os.Mkdir(dir, 0700); err != nil {
						t.Fatal(err)
					}
					if _, err := mobileAttachmentTestCall(t, connect(), end); err == nil {
						t.Fatal("resumed upload in a replacement directory")
					}
				}
			}
			message := fmt.Sprintf(`{"clientMessageId":%q,"target":{"workspaceId":%q,"model":{"providerId":"provider","modelId":"model"}},"message":"test"%s}`, fixtureInputID, item.ID, attachments)
			status := fmt.Sprintf(`{"clientMessageId":%q}`, fixtureInputID)
			got := inputTestCall(t, connect(), "session.send_input", message)
			if scenario == "replace" {
				if got.State != "notWritten" || got.Reason != "workspace_unavailable" || creates.Load()+imports.Load()+sends.Load() != 0 {
					t.Fatalf("same path reused: %+v", got)
				}
				return
			}
			if got.State != "created" || got.Input != "unknown" {
				t.Fatalf("lost submit reply: %+v", got)
			}
			if err := os.Rename(dir, dir+"-original"); err != nil {
				t.Fatal(err)
			}
			if err := os.Mkdir(dir, 0700); err != nil {
				t.Fatal(err)
			}
			want := inputTestCall(t, connect(), "session.send_status", status)
			if want.State != "accepted" || want.Event != "original" || inputTestCall(t, connect(), "session.send_input", message) != want ||
				creates.Load() != 1 || sends.Load() != 1 || (scenario == "attachment") != (imports.Load() == 1) {
				t.Fatalf("receipt=%+v create=%d import=%d submit=%d", want, creates.Load(), imports.Load(), sends.Load())
			}
			ticket.Generation = "2"
			if inputTestCall(t, connect(), "session.send_status", status).State != "unknown" {
				t.Fatal("another grant inherited the receipt")
			}
		})
	}
}
