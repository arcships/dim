package main

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"unicode/utf8"
)

const reviewGitLimit = 2 << 20

type reviewHead struct {
	Commit string `json:"commit"`
	Ref    string `json:"ref,omitempty"`
}

type reviewBranch struct {
	Ref string `json:"ref"`
	Tip string `json:"tip"`
}

type reviewCheckout struct {
	Kind      string         `json:"kind"`
	Reason    string         `json:"reason,omitempty"`
	Version   string         `json:"version,omitempty"`
	Scope     string         `json:"scope,omitempty"`
	Head      *reviewHead    `json:"head,omitempty"`
	Branches  []reviewBranch `json:"branches"`
	Suggested string         `json:"suggestedBaseRef,omitempty"`
	Truncated bool           `json:"branchesTruncated"`
	Changed   *int           `json:"changedFiles,omitempty"`
	Files     bool           `json:"filesAvailable,omitempty"`
}

type reviewWorktree struct {
	Branch  string `json:"branch"`
	Head    string `json:"head,omitempty"`
	Changed *int   `json:"changedFiles,omitempty"`
	State   string `json:"worktree"`
	Push    string `json:"push"`
	MR      string `json:"mrStatus"`
}

type reviewOutput struct {
	buffer    bytes.Buffer
	limit     int
	truncated bool
}

func (w *reviewOutput) Write(data []byte) (int, error) {
	if len(data) > w.limit-w.buffer.Len() {
		n, _ := w.buffer.Write(data[:w.limit-w.buffer.Len()])
		w.truncated = true
		return n, io.ErrShortWrite
	}
	return w.buffer.Write(data)
}

func (r *mobileReview) runGit(ctx context.Context, limit int, args ...string) (string, bool, error) {
	cmd := exec.CommandContext(ctx, "git", append(r.gitArgs, args...)...)
	cmd.Dir = r.cwd
	cmd.Env = []string{"PATH=" + os.Getenv("PATH"), "SystemRoot=" + os.Getenv("SystemRoot"), "LC_ALL=C",
		"GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=" + os.DevNull, "GIT_CEILING_DIRECTORIES=" + filepath.Dir(r.cwd),
		"GIT_TERMINAL_PROMPT=0", "GIT_NO_LAZY_FETCH=1", "GIT_LITERAL_PATHSPECS=1", "GIT_ALLOW_PROTOCOL="}
	output := &reviewOutput{limit: limit}
	cmd.Stdout = output
	if err := cmd.Run(); err != nil && !output.truncated {
		var exit *exec.ExitError
		if errors.As(err, &exit) && exit.ExitCode() == 1 && (args[0] == "symbolic-ref" || args[0] == "rev-parse" && args[1] == "--verify") {
			return "", false, nil
		}
		return "", false, errMobileReviewOffline
	}
	return output.buffer.String(), output.truncated, nil
}

func (r *mobileReview) git(ctx context.Context, args ...string) (string, error) {
	out, more, err := r.runGit(ctx, reviewGitLimit, args...)
	if more {
		return "", errMobileReviewOffline
	}
	return strings.TrimSuffix(out, "\n"), err
}

func (r *mobileReview) prepareGit(ctx context.Context) error {
	meta, err := r.root.Lstat(".git")
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil || !meta.IsDir() && !meta.Mode().IsRegular() {
		return errMobileReviewOffline
	}
	r.gitArgs = []string{"--no-optional-locks", "--no-pager", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=" + os.DevNull, "-c", "diff.renames=false"}
	top, err := r.git(ctx, "rev-parse", "--show-toplevel")
	if err != nil {
		return err
	}
	st, err := os.Stat(top)
	if err != nil || !os.SameFile(st, r.directory) {
		return errMobileReviewOffline
	}
	if meta.Mode().IsRegular() {
		dir, err := r.git(ctx, "rev-parse", "--absolute-git-dir")
		if err != nil {
			return err
		}
		path := filepath.Join(dir, "gitdir")
		info, err := os.Lstat(path)
		if err != nil || !info.Mode().IsRegular() || info.Size() > 4096 {
			return errMobileReviewOffline
		}
		link, err := os.ReadFile(path)
		if err != nil {
			return errMobileReviewOffline
		}
		back := strings.TrimSuffix(string(link), "\n")
		if !filepath.IsAbs(back) {
			back = filepath.Join(dir, back)
		}
		actual, err := os.Lstat(back)
		if err != nil || !os.SameFile(meta, actual) {
			return errMobileReviewOffline
		}
	}
	keys, err := r.git(ctx, "config", "--list", "--name-only", "-z")
	if err != nil {
		return err
	}
	drivers := make(map[string]bool)
	for key := range strings.SplitSeq(keys, "\x00") {
		driver, ok := strings.CutPrefix(key, "filter.")
		i := strings.LastIndexByte(driver, '.')
		if !ok || i < 1 || drivers[driver[:i]] {
			continue
		}
		name := driver[:i]
		if len(name) > 512 || len(drivers) >= 128 || strings.ContainsAny(name, "\r\n=") {
			return errMobileReviewOffline
		}
		drivers[name] = true
		prefix := "filter." + name + "."
		r.gitArgs = append(r.gitArgs, "-c", prefix+"clean=", "-c", prefix+"smudge=", "-c", prefix+"process=", "-c", prefix+"required=false")
	}
	r.available = true
	return nil
}

func (r *mobileReview) readHead(ctx context.Context) (reviewHead, error) {
	var head reviewHead
	if !r.available {
		return head, nil
	}
	var err error
	head.Commit, err = r.git(ctx, "rev-parse", "--verify", "--quiet", "HEAD^{commit}")
	if err != nil {
		return head, err
	}
	head.Ref, err = r.git(ctx, "symbolic-ref", "--quiet", "HEAD")
	if !utf8.ValidString(head.Ref) {
		return reviewHead{}, errMobileReviewOffline
	}
	return head, err
}

func (r *mobileReview) sameBase(ctx context.Context) bool {
	if r.base.Ref == "" {
		return true
	}
	tip, err := r.git(ctx, "rev-parse", "--verify", "--quiet", r.base.Ref+"^{commit}")
	return err == nil && tip == r.base.Tip
}

func (r *mobileReview) branches(ctx context.Context) ([]reviewBranch, string, bool, error) {
	out, err := r.git(ctx, "for-each-ref", "--count=257", "--format=%(refname)%00%(objectname)%00%(symref)", "refs/heads", "refs/remotes")
	if err != nil {
		return nil, "", false, err
	}
	branches := []reviewBranch{}
	suggested := ""
	for line := range strings.SplitSeq(out, "\n") {
		parts := strings.Split(line, "\x00")
		if len(parts) != 3 || !utf8.ValidString(line) || len(parts[0]) > 512 {
			continue
		}
		ref, tip, sym := parts[0], parts[1], parts[2]
		if sym != "" {
			continue
		}
		if len(branches) == 256 {
			return branches, suggested, true, nil
		}
		branches = append(branches, reviewBranch{ref, tip})
		if ref != r.head.Ref && (ref == "refs/heads/main" || suggested == "" && (ref == "refs/heads/master" || ref == "refs/remotes/origin/main")) {
			suggested = ref
		}
	}
	return branches, suggested, false, nil
}

func (r *mobileReview) status(ctx context.Context, ordinary bool) (any, error) {
	var count *int
	if r.head.Commit != "" {
		changes, more, err := r.changes(ctx, r.head.Commit)
		if err != nil {
			return nil, err
		}
		if !more {
			n := len(changes)
			count = &n
		}
	}
	if !ordinary {
		state := "ready"
		if !r.available {
			state = "missing"
		} else if r.head.Ref != "refs/heads/"+r.managed.branch {
			state = "diverged"
		}
		return reviewWorktree{r.managed.branch, r.head.Commit, count, state, "unknown", "unknown"}, nil
	}
	result := reviewCheckout{Kind: "unavailable", Reason: "not_git", Files: r.files}
	if r.available {
		result.Reason = "no_commits"
	}
	if r.head.Commit != "" {
		branches, suggested, more, err := r.branches(ctx)
		if err != nil {
			return nil, err
		}
		result = reviewCheckout{Kind: "ready", Version: r.version(), Head: &r.head, Scope: "repository", Branches: branches, Suggested: suggested, Truncated: more, Changed: count, Files: r.files}
	}
	return struct {
		Checkout reviewCheckout `json:"checkout"`
	}{result}, nil
}
