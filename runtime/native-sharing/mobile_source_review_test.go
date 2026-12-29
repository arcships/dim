package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
)

func sourceTestRoute(t *testing.T, cwd string) (*mobileBusiness, sourceQuery) {
	t.Helper()
	b := inputTestBusiness(t, mobileInputStore{}, func(req mobileInputTestRequest) string {
		if req.Method != "session.workspace.summaries" {
			t.Errorf("unexpected %s", req.Method)
			return ""
		}
		return fmt.Sprintf(`{"workspaces":[{"cwd":%q,"nonAcpSessionCount":1}]}`, cwd)
	})
	b.endpointID = "native-test"
	b.active = nil
	b.controls = negotiateMobileControls([]string{sourceReviewCapability}, []string{"session.workspace.summaries"}, nil, false)
	hash, _ := mobileWorkspaceIdentity(cwd)
	return b, sourceQuery{Endpoint: b.endpointID, Root: hash}
}

func sourceTestRead(t *testing.T, b *mobileBusiness, op string, q sourceQuery) mobileResponse {
	t.Helper()
	raw, err := json.Marshal(q)
	if err != nil {
		t.Fatal(err)
	}
	return b.respond(t.Context(), mobileRequest{Method: "source_control.review." + op, Params: raw})
}

func TestMobileSourceReview(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX CLI fixture")
	}
	for _, platform := range []string{"github", "gitlab"} {
		t.Run(platform, func(t *testing.T) {
			cwd := reviewTestRepo(t)
			cli := t.TempDir()
			t.Setenv("GH_CONFIG_DIR", cli)
			t.Setenv("PATH", cli+string(os.PathListSeparator)+os.Getenv("PATH"))
			const commands = `#!/bin/sh
set -eu
if [ "$1" = config ]; then
 case "$*" in
  "config get api_host --global --host gitlab.example.org") echo gitlab.example.org;;
  "config get api_protocol --global --host gitlab.example.org") echo https;;
  *) exit 1;;
 esac
 exit
fi
[ "$1" = api ] && [ "$2" = --hostname ] && [ "$4" = --method ] && [ "$5" = GET ] && [ "$#" = 6 ] || exit 1
head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
base=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
pr="{\"number\":7,\"title\":\"Read only\",\"state\":\"open\",\"html_url\":\"https://github.com/org/repo/pull/7\",\"base\":{\"ref\":\"main\",\"sha\":\"$base\",\"repo\":{\"id\":4}},\"head\":{\"sha\":\"$head\",\"ref\":\"work\"},\"changed_files\":1}"
mr="{\"iid\":7,\"title\":\"Read only\",\"state\":\"opened\",\"web_url\":\"https://gitlab.example.org/org/repo/-/merge_requests/7\",\"target_project_id\":4,\"source_branch\":\"work\",\"target_branch\":\"main\",\"sha\":\"$head\"}"
version="\"id\":10,\"base_commit_sha\":\"$base\",\"head_commit_sha\":\"$head\",\"start_commit_sha\":\"$base\""
case "$3:$6" in
 *:user) if [ -f "$GH_CONFIG_DIR/account" ]; then echo '{"id":6}'; else echo '{"id":3}';fi;;
 *:*/99) echo 'HTTP 404' >&2; exit 1;;
 github.com:repos/org/repo) echo '{"id":4,"full_name":"org/repo"}';;
 github.com:repos/org/repo/pulls\?*) if [ -f "$GH_CONFIG_DIR/change" ];then touch "$GH_CONFIG_DIR/account";fi; printf '[%s]' "$pr";;
 github.com:repos/org/repo/pulls/7) printf '%s' "$pr";;
 github.com:repos/org/repo/compare/$base...$head\?*) printf '{"base_commit":{"sha":"%s"},"merge_base_commit":{"sha":"%s"},"files":[{"filename":"api.txt","status":"added","additions":1,"patch":"+platform"}]}' "$base" "$base";;
 gitlab.example.org:projects/org%2Frepo) echo '{"id":4,"path_with_namespace":"org/repo"}';;
 gitlab.example.org:projects/4/merge_requests\?*) printf '[%s]' "$mr";;
 gitlab.example.org:projects/4/merge_requests/7) printf '%s' "$mr";;
 gitlab.example.org:projects/4/merge_requests/7/versions\?*) printf '[{%s}]' "$version";;
 gitlab.example.org:projects/4/merge_requests/7/versions/10) printf '{%s,"real_size":1,"state":"collected","diffs":[{"new_path":"api.txt","new_file":true,"diff":"+platform"}]}' "$version";;
 *) exit 1;;
esac
`
			for _, bin := range []string{"gh", "glab"} {
				if err := os.WriteFile(filepath.Join(cli, bin), []byte(commands), 0700); err != nil {
					t.Fatal(err)
				}
			}
			remote := "git@github.com:org/repo.git"
			if platform == "gitlab" {
				remote = "https://gitlab.example.org/org/repo.git"
			}
			reviewTestGit(t, cwd, "remote", "add", "origin", remote)
			b, q := sourceTestRoute(t, cwd)
			ok := func(op string) any {
				t.Helper()
				r := sourceTestRead(t, b, op, q)
				if r.Error != nil {
					t.Fatalf("%s: %+v", op, r.Error)
				}
				return r.Result
			}
			reject := func(op string) {
				t.Helper()
				if r := sourceTestRead(t, b, op, q); r.Error == nil || r.Result != nil {
					t.Fatalf("accepted %s: %+v", op, r)
				}
			}
			for _, op := range []string{"comment", "submit", "merge", "set_viewed", "prepare"} {
				reject(op)
			}
			q.Query = "99"
			if page := ok("list").(sourcePage); len(page.Entries) != 0 {
				t.Fatal(page)
			}
			q.Query = ""
			q.State = "opened"
			page := ok("list").(sourcePage)
			if len(page.Entries) != 1 || page.Entries[0].Number != 7 || page.Repository.Platform != platform {
				t.Fatal(page)
			}
			q.State = ""
			q.Number = 7
			item := ok("get").(sourceItem)
			wire, _ := json.Marshal(item)
			if item.Detail.Target != "main" || item.Detail.Version.Head != strings.Repeat("a", 40) || strings.Contains(string(wire), "writeActions") || strings.Contains(string(wire), "management") {
				t.Fatal(string(wire))
			}
			q.Version = &item.Detail.Version
			list := ok("diff").(sourceFiles)
			if !list.Complete || len(list.Files) != 1 || list.Files[0].Patch.Kind != "withheld" || list.Files[0].Patch.Text != "" {
				t.Fatal(list)
			}
			q.Path = "api.txt"
			one := ok("diff").(sourceSingle)
			if one.File.Change != "added" || one.File.Patch.Text != "+platform" || one.Version != *q.Version {
				t.Fatal(one)
			}
			q.Path = "one.txt"
			reject("diff")
			q.Path = ""
			q.Cursor = "other"
			if r := sourceTestRead(t, b, "diff", q); r.Error == nil || r.Error.Code != -32602 || r.Error.Message != "Invalid review cursor" {
				t.Fatal(r)
			}
			q.Cursor = ""
			q.Version.Head = strings.Repeat("c", 40)
			if r := sourceTestRead(t, b, "diff", q); r.Error == nil || r.Error.Data == nil || r.Error.Data.Reason != "version_changed" {
				t.Fatal(r)
			}
			q.Number, q.Version = 0, nil
			if platform == "github" {
				if err := os.WriteFile(filepath.Join(cli, "change"), nil, 0600); err != nil {
					t.Fatal(err)
				}
				reject("list")
				if _, err := os.Stat(filepath.Join(cli, "account")); err != nil {
					t.Fatal(err)
				}
			}
			q.Project = "wrong"
			reject("list")
			q.Project = ""
			q.Endpoint = "another"
			reject("list")
			q.Endpoint = b.endpointID
			root := q.Root
			q.Root = strings.Repeat("0", 64)
			reject("list")
			q.Root = root
			b.eligibility = &accountIOSEligibility{}
			reject("list")
			b.eligibility = nil
			checks := 0
			b.historyAuthorize = func(context.Context) error {
				checks++
				if checks > 1 {
					return sourceDenied
				}
				return nil
			}
			reject("list")
			b.historyAuthorize = func(context.Context) error { return nil }
			for _, url := range []string{"https://user:secret@github.com/org/repo", "https://unconfigured.example.org/org/repo", "file:///org/repo", "ssh://git@github.com/org/../repo"} {
				reviewTestGit(t, cwd, "remote", "set-url", "origin", url)
				reject("list")
			}
		})
	}
}

func TestMobileSourceReviewRequiresOrdinaryProjectAccess(t *testing.T) {
	cli := t.TempDir()
	name := "gh"
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	if err := os.WriteFile(filepath.Join(cli, name), nil, 0700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", cli)
	offer := []string{sourceReviewCapability, "source_control_review_write_v1", "source_control_review_management_v1", "source_control_review_worktree_v1"}
	for _, features := range [][]string{nil, {"session.workspace.summaries"}} {
		if controls := negotiateMobileControls(offer, features, &accountIOSPolicy{Name: iosStorePolicy}, true); len(controls) != 0 {
			t.Fatal(controls)
		}
		if controls := negotiateMobileControls(offer, features, nil, false); !slices.Equal(controls, offer[:1]) {
			t.Fatal(controls)
		}
	}
	if controls := negotiateMobileControls(offer, []string{"session.methods"}, nil, true); len(controls) != 0 {
		t.Fatal(controls)
	}
}

func TestMobileSourceReviewPrefersLiveWorktreeMembership(t *testing.T) {
	parent := reviewTestRepo(t)
	root := reviewTestRepo(t)
	hash, _ := mobileWorkspaceIdentity(parent)
	b := inputTestBusiness(t, mobileInputStore{}, func(req mobileInputTestRequest) string {
		switch req.Method {
		case "worktree.list":
			return `{"worktrees":[]}`
		case "session.workspace.summaries":
			return fmt.Sprintf(`{"workspaces":[{"cwd":%q,"nonAcpSessionCount":1}]}`, root)
		default:
			t.Errorf("unexpected %s", req.Method)
			return ""
		}
	})
	b.endpointID = "local"
	b.controls = []string{sourceReviewCapability}
	b.directory.groupWorktrees = true
	b.directory.worktrees = &mobileWorktreeIndex{byRoot: map[string]mobileWorktreeOrigin{root: {parent: parent}}}
	b.directory.workspace = map[string]string{hash: parent}
	r := sourceTestRead(t, b, "list", sourceQuery{Endpoint: b.endpointID, Root: hash})
	if r.Error == nil || r.Error.Data == nil || r.Error.Data.Reason != "source_control_access_denied" {
		t.Fatal(r)
	}
}
