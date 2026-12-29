package main

import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func reviewTestLink(t *testing.T, cwd, env string, files bool) *mobileBusiness {
	t.Helper()
	link := inputTestBusiness(t, mobileInputStore{}, func(req mobileInputTestRequest) string {
		switch req.Method {
		case "session.env.get":
			target := env
			if env == "offline" {
				target = "local"
			}
			return fmt.Sprintf(`{"defaultEnv":%q,"envs":[{"target":"local","online":%t,"cwd":%q}],"version":1}`, target, env != "offline", cwd)
		case "session.methods":
			if !files {
				return `{"methods":[]}`
			}
			return `{"methods":[{"name":"session.files.search","mutating":false}]}`
		case "session.workspace.summaries":
			return fmt.Sprintf(`{"workspaces":[{"cwd":%q,"nonAcpSessionCount":1}]}`, cwd)
		case "session.files.search":
			return `{"candidates":[{"relativePath":"one.txt"},{"relativePath":".env"},{"relativePath":"../outside"}]}`
		default:
			t.Errorf("unexpected native call %s", req.Method)
			return ""
		}
	})
	link.endpointID = "native-test"
	link.active.cwd = cwd
	link.active.endpointID = link.endpointID
	link.controls = negotiateMobileControls([]string{mobileGitStatusCapability, mobileWorkspaceReviewCapability, mobileSessionToolsCapability}, []string{"session.methods", mobileWorktreeListMethod}, nil, true)
	return link
}

func reviewCall(t *testing.T, b *mobileBusiness, method, suffix string) mobileResponse {
	t.Helper()
	return b.respond(t.Context(), mobileRequest{Method: method, Params: json.RawMessage(`{"sessionId":"s"` + suffix + "}")})
}

func reviewOK[T any](t *testing.T, b *mobileBusiness, method, suffix string) T {
	t.Helper()
	reply := reviewCall(t, b, method, suffix)
	if reply.Error != nil {
		t.Fatalf("%s %s: %+v", method, suffix, reply.Error)
	}
	wire, err := json.Marshal(reply.Result)
	if err != nil {
		t.Fatal(err)
	}
	var result T
	if err := json.Unmarshal(wire, &result); err != nil {
		t.Fatal(err)
	}
	return result
}

func reviewTestStatus(t *testing.T, b *mobileBusiness) reviewCheckout {
	t.Helper()
	return reviewOK[struct {
		Checkout reviewCheckout `json:"checkout"`
	}](t, b, "session.git.status", `,"checkout":true`).Checkout
}

func reviewTestGit(t *testing.T, cwd string, args ...string) string {
	t.Helper()
	c := exec.Command("git", args...)
	c.Dir = cwd
	c.Env = append(os.Environ(), "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL="+os.DevNull, "GIT_AUTHOR_NAME=test", "GIT_AUTHOR_EMAIL=test@example.org", "GIT_COMMITTER_NAME=test", "GIT_COMMITTER_EMAIL=test@example.org")
	out, err := c.CombinedOutput()
	if err != nil && !(args[0] == "merge" && strings.Contains(string(out), "CONFLICT")) {
		t.Fatalf("git %v: %v %s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func reviewTestWrite(t *testing.T, cwd, name, body string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(cwd, name), []byte(body), 0600); err != nil {
		t.Fatal(err)
	}
}

func reviewTestRepo(t *testing.T) string {
	t.Helper()
	cwd, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	reviewTestGit(t, cwd, "init", "-b", "main")
	reviewTestWrite(t, cwd, "one.txt", "before\n")
	reviewTestWrite(t, cwd, "two.txt", "gone\n")
	reviewTestGit(t, cwd, "add", ".")
	reviewTestGit(t, cwd, "commit", "-m", "initial")
	return cwd
}

func TestMobileReviewCheckout(t *testing.T) {
	cwd := reviewTestRepo(t)
	before := reviewTestGit(t, cwd, "rev-parse", "HEAD")
	reviewTestWrite(t, cwd, "one.txt", "after\n")
	if err := os.Remove(filepath.Join(cwd, "two.txt")); err != nil {
		t.Fatal(err)
	}
	reviewTestWrite(t, cwd, "three.txt", "new\n")
	b := reviewTestLink(t, cwd, "local", true)
	status := reviewTestStatus(t, b)
	if status.Kind != "ready" || !status.Files || status.Head.Ref != "refs/heads/main" || status.Head.Commit != before || status.Changed == nil || *status.Changed != 3 {
		t.Fatalf("%+v", status)
	}
	list := fmt.Sprintf(`,"mode":"working_tree","checkout":{"version":%q}`, status.Version)
	patch := fmt.Sprintf(`,"mode":"working_tree","checkout":{"version":%q,"expectedComparisonBase":%q},"path":"one.txt"`, status.Version, before)
	changes := reviewOK[reviewDiff](t, b, "session.git.diff", list)
	if changes.Truncated || len(changes.Files) != 3 || changes.Files[0].Status != "modified" || changes.Files[1].Status != "untracked" || changes.Files[2].Status != "deleted" {
		t.Fatalf("%+v", changes)
	}
	first := reviewOK[reviewDiff](t, b, "session.git.diff", patch)
	if first.Patch == nil || !strings.Contains(*first.Patch, "-before\n+after") {
		t.Fatalf("%+v", first)
	}
	reviewTestGit(t, cwd, "add", "one.txt")
	staged := reviewOK[reviewDiff](t, b, "session.git.diff", patch)
	if first.Revision == staged.Revision || changes.Revision == reviewOK[reviewDiff](t, b, "session.git.diff", list).Revision {
		t.Fatal("index-only change not detected")
	}
	reviewTestWrite(t, cwd, "one.txt", "rewritten\n")
	if err := reviewCall(t, b, "session.git.diff", patch+`,"expectedRevision":"`+staged.Revision+`"`).Error; err == nil || err.Data == nil || err.Data.Kind != "revision_changed" {
		t.Fatalf("stale diff accepted: %+v", err)
	}
	if got := reviewOK[reviewDiff](t, b, "session.git.diff", strings.Replace(patch, "one.txt", "two.txt", 1)); got.Patch == nil || !strings.Contains(*got.Patch, "-gone") {
		t.Fatal("deletion unavailable")
	}
	reviewTestGit(t, cwd, "checkout", "-b", "side")
	for _, request := range []string{list, patch} {
		reviewVersionChanged(t, b, request)
	}
	next := reviewTestStatus(t, b)
	branch := fmt.Sprintf(`,"mode":"branch","checkout":{"version":%q,"base":{"ref":"refs/heads/main","tip":%q}}`, next.Version, before)
	if actual := reviewOK[reviewDiff](t, b, "session.git.diff", branch); actual.Comparison != before {
		t.Fatalf("%+v", actual)
	}
	reviewTestGit(t, cwd, "commit", "-am", "new")
	reviewTestGit(t, cwd, "branch", "-f", "main", "HEAD")
	reviewVersionChanged(t, b, branch)
}

func reviewVersionChanged(t *testing.T, b *mobileBusiness, params string) {
	t.Helper()
	reply := reviewCall(t, b, "session.git.diff", params)
	if reply.Error == nil {
		t.Fatal("stale comparison accepted")
	}
	data, err := json.Marshal(reply.Error.Data)
	if err != nil || string(data) != `{"reason":"version_changed"}` {
		t.Fatalf("stale checkout error data: %s (%v)", data, err)
	}
}

func TestMobileReviewWorktreeAndConflicts(t *testing.T) {
	source := reviewTestRepo(t)
	nested := filepath.Join(source, "nested", "child")
	reviewTestGit(t, source, "worktree", "add", "-b", "topic", nested)
	reviewTestWrite(t, nested, "conflict.txt", "child\n")
	reviewTestGit(t, nested, "add", "conflict.txt")
	reviewTestGit(t, nested, "commit", "-m", "child")
	reviewTestWrite(t, source, "conflict.txt", "parent\n")
	reviewTestGit(t, source, "add", "conflict.txt")
	reviewTestGit(t, source, "commit", "-m", "parent")
	b := reviewTestLink(t, nested, "local", true)
	b.directory.worktrees = &mobileWorktreeIndex{byRoot: map[string]mobileWorktreeOrigin{nested: {source: source, parent: source, branch: "topic", sessions: []string{"s"}}}}
	status := reviewOK[reviewWorktree](t, b, "session.git.status", "")
	if status.Branch != "topic" || status.State != "ready" || status.Head != reviewTestGit(t, nested, "rev-parse", "HEAD") {
		t.Fatalf("%+v", status)
	}
	diff := reviewOK[reviewDiff](t, b, "session.git.diff", `,"mode":"branch"`)
	if diff.Comparison != reviewTestGit(t, nested, "merge-base", "main", "HEAD") || len(diff.Files) != 1 {
		t.Fatalf("%+v", diff)
	}
	reviewTestGit(t, nested, "merge", "main")
	conflict := reviewOK[reviewDiff](t, b, "session.git.diff", `,"mode":"working_tree"`)
	if len(conflict.Files) != 1 || !conflict.Files[0].Conflict || conflict.Files[0].Status != "modified" {
		t.Fatalf("AA: %+v", conflict)
	}
	patch := reviewOK[reviewDiff](t, b, "session.git.diff", `,"mode":"working_tree","path":"conflict.txt"`)
	if patch.Patch == nil || !strings.Contains(*patch.Patch, "<<<<<<<") {
		t.Fatalf("conflict missing: %+v", patch)
	}
}

func TestMobileReviewTargetAndGrants(t *testing.T) {
	cwd := reviewTestRepo(t)
	nested := filepath.Join(cwd, "inner")
	if err := os.Mkdir(nested, 0700); err != nil {
		t.Fatal(err)
	}
	b := reviewTestLink(t, nested, "local", true)
	if got := reviewTestStatus(t, b); got.Reason != "not_git" {
		t.Fatalf("ancestor exposed: %+v", got)
	}
	reviewTestGit(t, nested, "init", "-b", "main")
	if got := reviewTestStatus(t, b); got.Reason != "no_commits" {
		t.Fatalf("%+v", got)
	}
	for _, suffix := range []string{`,"endpointId":"other"`, `,"projectId":"other"`} {
		if reviewCall(t, b, "session.git.status", `,"checkout":true`+suffix).Error == nil {
			t.Fatal("wrong target")
		}
	}
	if err := os.Rename(nested, nested+"-old"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(nested, 0700); err != nil {
		t.Fatal(err)
	}
	if reviewCall(t, b, "session.git.status", `,"checkout":true`).Error == nil {
		t.Fatal("replaced checkout")
	}
	other := reviewTestLink(t, cwd, "remote", true)
	if reviewCall(t, other, "session.git.status", `,"checkout":true`).Error == nil {
		t.Fatal("remote target fell back to local")
	}
	if reviewCall(t, reviewTestLink(t, cwd, "offline", true), "session.git.status", `,"checkout":true`).Error == nil {
		t.Fatal("offline target")
	}
	other.active = nil
	if err := reviewCall(t, other, "session.git.status", `,"checkout":true`).Error; err == nil || err.Code != -32000 {
		t.Fatalf("not attached: %+v", err)
	}
	b = reviewTestLink(t, cwd, "local", false)
	if reviewTestStatus(t, b).Files || reviewCall(t, b, "session.workspace.files.read", `,"checkout":true,"path":"one.txt"`).Error == nil {
		t.Fatal("git implies file grant")
	}
	b = reviewTestLink(t, cwd, "local", true)
	hash, _ := mobileWorkspaceIdentity(cwd)
	route := fmt.Sprintf(`,"checkout":true,"endpointId":"native-test","projectId":"native-test:%s"`, hash)
	if got := reviewOK[reviewFile](t, b, "session.workspace.files.read", route+`,"path":"one.txt"`); got.Text != "before\n" {
		t.Fatal("ordinary route unavailable")
	}
	b.controls = []string{mobileGitStatusCapability, mobileWorkspaceReviewCapability}
	if reviewTestStatus(t, b).Files || reviewCall(t, b, "session.workspace.files.read", route+`,"path":"one.txt"`).Error == nil || reviewCall(t, b, "session.workspace.files.list", route).Error == nil {
		t.Fatal("missing independent file capability")
	}
	if got := negotiateMobileControls(b.controls, nil, &accountIOSPolicy{Name: iosStorePolicy}, true); len(got) != 0 {
		t.Fatalf("Store negotiated %v", got)
	}
	b.controls = append(b.controls, mobileSessionToolsCapability)
	b.eligibility = &accountIOSEligibility{}
	for _, name := range []string{"session.git.status", "session.git.diff", "session.workspace.files.list", "session.workspace.files.read"} {
		if reviewCall(t, b, name, `,"checkout":true`).Error == nil {
			t.Fatalf("Store bypass: %s", name)
		}
	}
}

func TestMobileReviewFiles(t *testing.T) {
	cwd := t.TempDir()
	b := reviewTestLink(t, cwd, "local", true)
	reviewTestWrite(t, cwd, "one.txt", "")
	reviewTestWrite(t, cwd, "binary", "x\x00y")
	reviewTestWrite(t, cwd, ".env", "private")
	reviewTestWrite(t, cwd, "id_rsa", "private")
	if err := os.Symlink(t.TempDir(), filepath.Join(cwd, "outside")); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"outside", "outside/one", "../one", "/absolute", ".env", ".git/config", "id_rsa", "x/../one.txt"} {
		if reviewCall(t, b, "session.workspace.files.read", fmt.Sprintf(`,"checkout":true,"path":%q`, name)).Error == nil {
			t.Fatalf("read %q", name)
		}
	}
	list := reviewOK[reviewFileList](t, b, "session.workspace.files.list", `,"checkout":true`)
	if len(list.Entries) != 2 {
		t.Fatalf("%+v", list)
	}
	search := reviewOK[reviewFileList](t, b, "session.workspace.files.list", `,"checkout":true,"query":"one"`)
	if len(search.Entries) != 1 || search.Entries[0].Path != "one.txt" {
		t.Fatalf("search %+v", search)
	}
	read := func(name string) string { return fmt.Sprintf(`,"checkout":true,"path":%q`, name) }
	if got := reviewOK[reviewFile](t, b, "session.workspace.files.read", read("one.txt")); got.Kind != "text" || got.Text != "" || got.Truncated {
		t.Fatal("empty misclassified")
	}
	if got := reviewOK[reviewFile](t, b, "session.workspace.files.read", read("binary")); got.Kind != "binary" || got.Text != "" {
		t.Fatal("binary misclassified")
	}
	for _, name := range []string{"a", "b"} {
		reviewTestWrite(t, cwd, name, strings.Repeat("x", reviewPageBytes)+"end")
		first := reviewOK[reviewFile](t, b, "session.workspace.files.read", read(name))
		if first.Next != reviewPageBytes || !first.Truncated {
			t.Fatalf("page: %d", first.Next)
		}
	}
	reviewTestWrite(t, cwd, "a", strings.Repeat("x", reviewPageBytes)+"new")
	offset := fmt.Sprintf(`,"offset":%d`, reviewPageBytes)
	if reviewCall(t, b, "session.workspace.files.read", read("a")+offset).Error == nil {
		t.Fatal("mixed body")
	}
	if got := reviewOK[reviewFile](t, b, "session.workspace.files.read", read("b")+offset); got.Text != "end" {
		t.Fatal("unrelated file expired")
	}
	for i := range reviewListPage {
		reviewTestWrite(t, cwd, fmt.Sprintf("doc%d", i), "x")
	}
	page := reviewOK[reviewFileList](t, b, "session.workspace.files.list", `,"checkout":true`)
	if page.Cursor == "" || len(page.Entries) != reviewListPage {
		t.Fatal("page missing")
	}
	reviewTestWrite(t, cwd, "new", "fresh")
	if reviewCall(t, b, "session.workspace.files.list", `,"checkout":true,"cursor":"`+page.Cursor+`"`).Error == nil {
		t.Fatal("mixed listing")
	}
}

func TestMobileReviewDisablesExternalGitDrivers(t *testing.T) {
	cwd := reviewTestRepo(t)
	marker := filepath.Join(t.TempDir(), "ran")
	reviewTestWrite(t, cwd, ".gitattributes", "*.txt filter=bad diff=bad\n")
	for _, key := range []string{"filter.bad.clean", "filter.bad.process", "diff.bad.command", "diff.bad.textconv", "diff.external", "core.fsmonitor"} {
		reviewTestGit(t, cwd, "config", key, "touch "+marker)
	}
	reviewTestWrite(t, cwd, "one.txt", strings.Repeat("new\n", reviewPageBytes))
	b := reviewTestLink(t, cwd, "local", true)
	status := reviewTestStatus(t, b)
	if !slices.Contains(status.Branches, reviewBranch{"refs/heads/main", status.Head.Commit}) {
		t.Fatal("missing main")
	}
	result := reviewOK[reviewDiff](t, b, "session.git.diff", fmt.Sprintf(`,"mode":"working_tree","path":"one.txt","checkout":{"version":%q,"expectedComparisonBase":%q}`, status.Version, status.Head.Commit))
	if result.Patch == nil || !result.Truncated || len(*result.Patch) > reviewPageBytes {
		t.Fatal("patch not bounded")
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatal("Git invoked an external command")
	}
}
