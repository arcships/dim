package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestMobileParityRestrictedGrantsDoNotGainOperations(t *testing.T) {
	offers := []string{
		mobileCreatePreferencesCapability, mobileCreateWorktreeCapability, mobileSessionToolsCapability,
		mobileAttentionCapability, mobileDirectoriesCapability,
	}
	for _, policy := range []*accountIOSPolicy{{Name: iosStorePolicy}, {Name: iosNanoPolicy}} {
		if got := negotiateMobileControls(offers, nil, policy, true); len(got) != 0 {
			t.Fatalf("restricted grant received %v", got)
		}
	}

}

func TestMobileQueueNeverReturnsOrWithdrawsAnotherGrantsInput(t *testing.T) {
	store := newMobileInputStore(t.TempDir(), accountTicket{AuthorizedClientID: "regular"})
	id, err := mobileClientUUID(fixtureInputID)
	if err != nil {
		t.Fatal(err)
	}
	record := mobileInputRecord{ID: fixtureInputID, NativeID: store.nativeID(id), Intent: "intent",
		Phase: inputAccepted, Event: "owned", Target: v4MobileTarget{"s", "real-branch"}}
	if err := store.save(record); err != nil {
		t.Fatal(err)
	}
	b := inputTestBusiness(t, store, func(req mobileInputTestRequest) string {
		switch req.Method {
		case "session.methods":
			return `{"methods":[{"name":"session.input.pending","mutating":false},{"name":"session.input.withdraw","mutating":true}]}`
		case "session.input.pending":
			return `{"branchId":"real-branch","inputs":[{"inputId":"owned","mode":"queue","user":{"content":[{"type":"text","text":"ordinary"}]}},{"inputId":"protected","mode":"queue","user":{"content":[{"type":"text","text":"restricted"}]}}]}`
		case "session.input.withdraw":
			if !strings.Contains(string(req.Params), `"inputId":"owned"`) {
				t.Errorf("withdrew another grant's input: %s", req.Params)
			}
			return `{"status":"deleted","sequence":9}`
		default:
			t.Errorf("unrecognized native method %s", req.Method)
			return ""
		}
	})
	b.controls = []string{mobileSessionToolsCapability}
	b.historyAuthorize = func(context.Context) error { return nil }
	call := func(method, suffix string) mobileResponse {
		return b.respond(t.Context(), mobileRequest{Method: method, Params: json.RawMessage(
			`{"sessionId":"s","branchId":"real-branch"` + suffix + "}")})
	}
	list := call("session.input.pending", "")
	body, _ := json.Marshal(list.Result)
	if list.Error != nil || !strings.Contains(string(body), "ordinary") || strings.Contains(string(body), "restricted") {
		t.Fatalf("queue view escaped its owner: %s error: %+v", body, list.Error)
	}
	if reply := call("session.input.withdraw", `,"inputId":"protected"`); reply.Error == nil {
		t.Fatal("withdrew a protected input")
	}
	if reply := call("session.input.withdraw", `,"inputId":"owned"`); reply.Error != nil {
		t.Fatalf("owned withdrawal failed: %+v", reply)
	}
}

func TestMobileDirectoriesStayUnderCatalogRoot(t *testing.T) {
	root := t.TempDir()
	if err := os.Mkdir(filepath.Join(root, "child"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(t.TempDir(), filepath.Join(root, "outside")); err != nil {
		t.Skipf("symlinks unavailable: %v", err)
	}
	b := inputTestBusiness(t, mobileInputStore{}, func(req mobileInputTestRequest) string {
		if req.Method != "workspace.files.directories" {
			t.Errorf("unexpected native method %s", req.Method)
		}
		return `{"directories":[{"name":"child"},{"name":"outside"},{"name":"../escape"}]}`
	})
	b.controls = []string{mobileDirectoriesCapability}
	b.historyAuthorize = func(context.Context) error { return nil }
	workspace, _ := mobileWorkspaceIdentity(root)
	b.directory.workspace = map[string]string{workspace: root}
	list := func(path string) mobileResponse {
		raw, _ := json.Marshal(map[string]string{"workspaceId": workspace, "relativePath": path})
		return b.respond(t.Context(), mobileRequest{Method: "workspace.scoped_directories", Params: raw})
	}
	reply := list("")
	data, _ := json.Marshal(reply.Result)
	if reply.Error != nil || string(data) != `{"directories":["child"]}` {
		t.Fatalf("directory projection escaped its root: %s error %+v", data, reply.Error)
	}
	for _, path := range []string{"../escape", "/tmp", "outside"} {
		if reply := list(path); reply.Error == nil {
			t.Errorf("opened out-of-root path %q", path)
		}
	}
}
