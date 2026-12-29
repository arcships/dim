package main

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestMobileParityRestrictedGrantsDoNotGainOperations(t *testing.T) {
	offers := []string{
		mobileCreatePreferencesCapability, mobileCreateWorktreeCapability, mobileSessionToolsCapability,
		mobileAttentionCapability, mobileDirectoriesCapability,
	}
	for _, policy := range []*accountIOSPolicy{{Name: iosStorePolicy}, {Name: "ios_nano_v1"}} {
		if got := negotiateMobileControls(offers, nil, policy, true); len(got) != 0 {
			t.Fatalf("restricted grant received %v", got)
		}
	}

}

func TestMobileQueueNeverReturnsOrWithdrawsAnotherGrantsInput(t *testing.T) {
	dir := t.TempDir()
	regular := newMobileInputStore(dir, accountTicket{AuthorizedClientID: "regular"})
	other := newMobileInputStore(dir, accountTicket{AuthorizedClientID: "other"})
	target := v4MobileTarget{"s", "real-branch"}
	seed := func(store mobileInputStore, id, event string) {
		t.Helper()
		native, err := store.operationID(id, false)
		if err != nil {
			t.Fatal(err)
		}
		if err := store.save(mobileInputRecord{ID: id, NativeID: native, Intent: "intent",
			Phase: inputAccepted, Event: event, Target: target}); err != nil {
			t.Fatal(err)
		}
	}
	seed(regular, fixtureInputID, "first")
	seed(regular, "12345678-8c60-4d54-9000-123456789abd", "second")
	seed(other, fixtureInputID, "third")
	connect := func(store mobileInputStore) *mobileBusiness {
		b := inputTestBusiness(t, store, func(req mobileInputTestRequest) string {
			switch req.Method {
			case "session.methods":
				return `{"methods":[{"name":"session.input.pending","mutating":false},{"name":"session.input.update","mutating":true},{"name":"session.input.withdraw","mutating":true}]}`
			case "session.input.pending":
				return `{"branchId":"real-branch","inputs":[{"inputId":"first","mode":"queue","user":{"content":[{"type":"text","text":"earlier"}]}},{"inputId":"second","mode":"queue","user":{"content":[{"type":"text","text":"later"}]}},{"inputId":"third","mode":"queue","user":{"content":[{"type":"text","text":"other phone"}]}}]}`
			case "session.input.withdraw":
				return `{"status":"deleted","sequence":9}`
			default:
				t.Errorf("unexpected native method %s", req.Method)
				return ""
			}
		})
		b.controls = []string{mobileSessionToolsCapability}
		b.historyAuthorize = func(context.Context) error { return nil }
		return b
	}
	call := func(b *mobileBusiness, method, suffix string) mobileResponse {
		return b.respond(t.Context(), mobileRequest{Method: method, Params: json.RawMessage(
			`{"sessionId":"s","branchId":"real-branch"` + suffix + "}")})
	}
	first := connect(regular)
	tools := call(first, "session.tools", "")
	body, _ := json.Marshal(tools.Result)
	if tools.Error != nil || strings.Contains(string(body), "session.input.update") || !strings.Contains(string(body), "session.input.withdraw") {
		t.Fatalf("unsafe queue controls: %s %+v", body, tools.Error)
	}
	if reply := call(first, "session.input.update", `,"inputId":"first","text":"change"`); reply.Error == nil || reply.Error.Code != -32601 {
		t.Fatalf("stale client could replace pending inputs: %+v", reply)
	}
	for _, tc := range []struct {
		store mobileInputStore
		want  []mobileHeldInput
	}{
		{regular, []mobileHeldInput{{ID: "first", Text: "earlier", Withdrawable: true}, {ID: "second", Text: "later", Withdrawable: true}}},
		{other, []mobileHeldInput{{ID: "third", Text: "other phone", Withdrawable: true}}},
	} {
		phone := connect(tc.store)
		status := inputTestCall(t, phone, "session.send_status", `{"clientMessageId":"`+fixtureInputID+`"}`)
		if status.State != "accepted" || status.Event != tc.want[0].ID {
			t.Fatalf("original receipt changed: %+v", status)
		}
		list := call(phone, "session.input.pending", "")
		body, _ := json.Marshal(list.Result)
		var pending struct {
			Inputs []mobileHeldInput `json:"inputs"`
		}
		if list.Error != nil || json.Unmarshal(body, &pending) != nil || !slices.Equal(pending.Inputs, tc.want) {
			t.Fatalf("pending after reconnect: %s %+v", body, list.Error)
		}
		for _, id := range []string{"first", "second", "third"} {
			owned := slices.ContainsFunc(tc.want, func(row mobileHeldInput) bool { return row.ID == id })
			reply := call(phone, "session.input.withdraw", `,"inputId":"`+id+`"`)
			if (reply.Error == nil) != owned {
				t.Fatalf("wrong withdrawal for %s: %+v", id, reply)
			}
		}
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

func TestMobileQueueRecallOnlyForAnUnchangedPlainInput(t *testing.T) {
	const target = `{"sessionId":"s","branchId":"real-branch"}`
	const text = "  keep\nthis draft  "
	const plain = `{"type":"text","text":"  keep\nthis draft  "}`
	const blocks = `,"hasRawBlocks":false`
	original := mobileInputTarget{SessionID: "s", BranchID: "real-branch"}
	intent := mobileTestIntent(original, text, false)
	fileIntent, err := mobileInputIntent(original, "", []mobileInputAttachment{{ID: "u1", Name: "notes.md"}}, false)
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name, content, metadata, intent string
		legacy, recallable              bool
	}{
		{"plain", plain, blocks, intent, false, true},
		{"without feature", plain, blocks, intent, true, false},
		{"missing evidence", plain, "", intent, false, false},
		{"raw context", plain, `,"hasRawBlocks":true`, intent, false, false},
		{"references", plain, blocks + `,"references":[{"kind":"session","sessionId":"other"}]`, intent, false, false},
		{"image", plain + `,{"type":"image"}`, blocks, intent, false, false},
		{"changed", `{"type":"text","text":"changed"}`, blocks, intent, false, false},
		{"imported file", `{"type":"text","text":"[notes.md](</native/notes.md>)"}`, blocks, fileIntent, false, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			store := newMobileInputStore(t.TempDir(), accountTicket{Generation: "g"})
			id, err := store.operationID(fixtureInputID, false)
			if err != nil {
				t.Fatal(err)
			}
			record := mobileInputRecord{
				ID: fixtureInputID, NativeID: id, Original: original, Target: v4MobileTarget{"s", "real-branch"},
				Intent: tc.intent, Phase: inputAccepted, Event: "held",
			}
			if err := store.save(record); err != nil {
				t.Fatal(err)
			}
			phone := inputTestBusiness(t, store, func(req mobileInputTestRequest) string {
				switch req.Method {
				case "session.methods":
					return `{"methods":[{"name":"session.input.pending","mutating":false},{"name":"session.input.withdraw","mutating":true}]}`
				case "session.input.pending":
					if strings.Contains(string(req.Params), `"includeBlockPresence":true`) == tc.legacy {
						t.Errorf("unexpected block presence query: %s", req.Params)
					}
					return `{"branchId":"real-branch","inputs":[{"inputId":"held","mode":"queue","applied":false,"user":{"content":[` + tc.content + `]}` + tc.metadata + `}]}`
				default:
					t.Errorf("unexpected method %s", req.Method)
					return ""
				}
			})
			phone.controls = []string{mobileSessionToolsCapability}
			phone.queueBlocks = !tc.legacy
			list := phone.respond(t.Context(), mobileRequest{Method: "session.input.pending", Params: json.RawMessage(target)})
			body, _ := json.Marshal(list.Result)
			var pending struct {
				Inputs []mobileHeldInput `json:"inputs"`
			}
			if list.Error != nil || json.Unmarshal(body, &pending) != nil || len(pending.Inputs) != 1 || !strings.Contains(string(body), `"recallable":`) {
				t.Fatalf("missing queued input: %s %+v", body, list.Error)
			}
			row := pending.Inputs[0]
			if row.Recallable != tc.recallable || row.Editable || !row.Withdrawable || row.Recallable && row.Text != text {
				t.Fatalf("unexpected queue controls: %s", body)
			}
		})
	}
}
