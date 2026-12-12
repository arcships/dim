package main

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"testing"
)

func TestMobilePermissionUpdatesKeepTheHostLimitAndOwnerRules(t *testing.T) {
	current := mobileNativePermission{Version: 7, Policy: mobilePermissionPolicy{
		Preset: "workspace-write", AllowedTools: []string{"format"}, DisallowedTools: []string{"network"},
	}}
	b := inputTestBusiness(t, mobileInputStore{}, func(req mobileInputTestRequest) string {
		switch req.Method {
		case mobileModelQuery:
			return `{"models":[]}`
		case mobileNativePermissionGet:
		case mobileNativePermissionUpdate:
			var params struct {
				v4MobileTarget
				Version uint64                 `json:"expectedVersion"`
				Policy  mobilePermissionPolicy `json:"policy"`
			}
			if err := json.Unmarshal(req.Params, &params); err != nil || params.BranchID != "real-branch" ||
				current.Version != params.Version || !slices.Equal(params.Policy.AllowedTools, current.Policy.AllowedTools) ||
				!slices.Equal(params.Policy.DisallowedTools, current.Policy.DisallowedTools) {
				t.Errorf("permission update changed owner rules or target: %s", req.Params)
				return ""
			}
			current.Version++
			current.Policy = params.Policy
		default:
			t.Errorf("unexpected native method %s", req.Method)
			return ""
		}
		data, _ := json.Marshal(current)
		return string(data)
	})
	b.modelQuery, b.controls = true, []string{mobilePermissionUpdateCapability}
	b.historyAuthorize = func(context.Context) error { return nil }
	b.inputAuthorize = func(context.Context) error { return nil }
	call := func(method, params string) mobileResponse {
		return b.respond(t.Context(), mobileRequest{ID: json.RawMessage("1"), Method: method, Params: json.RawMessage(params)})
	}
	settings := call("model.list", `{"sessionId":"s"}`)
	list, ok := settings.Result.(mobileModelList)
	if !ok || list.Permission == nil || list.Permission.Version != 7 ||
		!slices.Equal(list.Permission.Allowed, []string{"read-only", "workspace-write"}) {
		t.Fatalf("permission options did not reflect the local ceiling: %+v", settings)
	}
	for _, request := range []string{
		`{"sessionId":"s","branchId":"real-branch","expectedVersion":7,"preset":"full-access"}`,
		`{"sessionId":"s","branchId":"other","expectedVersion":7,"preset":"read-only"}`,
	} {
		if response := call("session.set_permission_preset", request); response.Error == nil {
			t.Fatalf("invalid permission mutation was accepted: %s", request)
		}
	}
	if reply := call("session.set_permission_preset", `{"sessionId":"s","branchId":"real-branch","expectedVersion":7,"preset":"read-only"}`); reply.Error != nil {
		t.Fatalf("could not narrow permission: %+v", reply)
	}
	restore := `{"sessionId":"s","branchId":"real-branch","expectedVersion":8,"preset":"workspace-write"}`
	if reply := call("session.set_permission_preset", restore); reply.Error != nil {
		t.Fatalf("could not restore permission within the pinned limit: %+v", reply)
	}
	b.inputAuthorize = func(context.Context) error { return errors.New("revoked") }
	if reply := call("session.set_permission_preset", `{"sessionId":"s","branchId":"real-branch","expectedVersion":9,"preset":"read-only"}`); reply.Error == nil {
		t.Fatal("revoked grant changed permission")
	}
}

func TestMobileGoalUsesNativeGoalOperationsOnlyOnUnrestrictedGrants(t *testing.T) {
	nativeMethods := `{"methods":[{"name":"session.goal.get","mutating":false},{"name":"session.goal.set","mutating":true},{"name":"session.goal.pause","mutating":true},{"name":"session.goal.resume","mutating":true}]}`
	offers := []string{mobileGoalCapability}
	features := []string{mobileModelQuery, "session.methods"}
	if len(negotiateMobileControls(offers, features, &accountIOSPolicy{Name: iosStorePolicy}, true)) != 0 {
		t.Fatal("Store advertised an unguarded native Goal operation")
	}
	state := ""
	b := inputTestBusiness(t, mobileInputStore{}, func(req mobileInputTestRequest) string {
		switch req.Method {
		case "session.methods":
			return nativeMethods
		case "session.goal.get":
			if state == "" {
				return `{"branchId":"real-branch","through":4,"goal":null}`
			}
			data, _ := json.Marshal(map[string]any{"branchId": "real-branch", "through": 5, "goal": map[string]any{"objective": "finish", "status": map[string]string{"kind": state}}})
			return string(data)
		case "session.goal.set":
			if string(req.Params) != `{"sessionId":"s","branchId":"real-branch","objective":"finish"}` {
				t.Errorf("goal set changed its target or objective: %s", req.Params)
			}
			state = "active"
		case "session.goal.pause":
			state = "paused"
		case "session.goal.resume":
			state = "active"
		default:
			t.Errorf("unexpected native Goal operation %s", req.Method)
			return ""
		}
		return `{"sequence":5}`
	})
	b.controls = negotiateMobileControls(offers, features, nil, true)
	b.inputAuthorize = func(context.Context) error { return nil }
	call := func(params string, want string) {
		t.Helper()
		reply := b.respond(t.Context(), mobileRequest{
			ID: json.RawMessage("1"), Method: "session.set_goal_mode", Params: json.RawMessage(params),
		})
		if want == "" {
			if reply.Error == nil {
				t.Fatal("stale or policy-restricted goal mutation was accepted")
			}
			return
		}
		got, ok := reply.Result.(*mobileGoalState)
		if reply.Error != nil || !ok || got.Status != want {
			t.Fatalf("goal change = %+v, want %s", reply, want)
		}
	}
	start := `{"sessionId":"s","branchId":"real-branch","status":"none","currentGoal":"","mode":"goal","objective":"finish"}`
	call(start, "active")
	call(start, "")
	call(`{"sessionId":"s","branchId":"real-branch","status":"active","currentGoal":"finish","mode":"agent"}`, "paused")
	resume := `{"sessionId":"s","branchId":"real-branch","status":"paused","currentGoal":"finish","mode":"goal","objective":"finish"}`
	b.eligibility = &accountIOSEligibility{}
	call(resume, "")
	b.eligibility = nil
	call(resume, "active")
}
