package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"os/exec"
	"regexp"
	"strconv"
	"strings"
)

const sourceReviewCapability = "source_control_review_v1"
const sourceReviewPageSize = 50

var errSourceCursor = errors.New("Invalid review cursor")
var errSourceNotFound = errors.New("Review resource not found")

type sourceFailure string

func (e sourceFailure) Error() string { return string(e) }

const (
	sourceNoRepo      sourceFailure = "source_control_no_repository"
	sourceAuth        sourceFailure = "source_control_auth_required"
	sourceDenied      sourceFailure = "source_control_access_denied"
	sourceUnavailable sourceFailure = "source_control_unavailable"
	sourceChanged     sourceFailure = "version_changed"
)

type sourceQuery struct {
	Root     string         `json:"workspaceRootHash"`
	Endpoint string         `json:"endpointId"`
	Project  string         `json:"projectId"`
	State    string         `json:"state"`
	Query    string         `json:"query"`
	Cursor   string         `json:"cursor"`
	Number   int            `json:"number"`
	Version  *sourceVersion `json:"version"`
	Path     string         `json:"path"`
}

type sourceRepo struct {
	Platform string `json:"platform"`
	Host     string `json:"host"`
	ID       int64  `json:"repositoryId"`
	Name     string `json:"name"`
}
type sourceVersion struct {
	Platform string `json:"platform"`
	Base     string `json:"base"`
	Head     string `json:"head"`
	Target   string `json:"targetBranch"`
	ID       int64  `json:"id,omitempty"`
	Start    string `json:"start,omitempty"`
}
type sourceEntry struct {
	Number  int    `json:"number"`
	Title   string `json:"title"`
	State   string `json:"state"`
	URL     string `json:"webUrl"`
	Author  string `json:"author,omitempty"`
	Updated string `json:"updatedAt,omitempty"`
}
type sourceDetail struct {
	sourceEntry
	Source      string        `json:"sourceBranch"`
	Target      string        `json:"targetBranch"`
	Description string        `json:"description,omitempty"`
	Checks      string        `json:"checks,omitempty"`
	Review      string        `json:"reviewStatus,omitempty"`
	Merge       string        `json:"mergeStatus,omitempty"`
	Version     sourceVersion `json:"version"`
}
type sourcePage struct {
	Repository sourceRepo    `json:"repository"`
	Entries    []sourceEntry `json:"entries"`
	Next       string        `json:"nextCursor,omitempty"`
}
type sourceItem struct {
	Repository sourceRepo   `json:"repository"`
	Detail     sourceDetail `json:"detail"`
}

func sourceVerificationError(err error) error {
	if errors.Is(err, context.DeadlineExceeded) || errors.Is(err, context.Canceled) ||
		errors.Is(err, errMobileBackendRead) || errors.Is(err, errMobileDirectoryIncomplete) || errors.Is(err, sourceUnavailable) {
		return sourceUnavailable
	}
	return sourceDenied
}

func (b *mobileBusiness) sourceWorkspace(ctx context.Context, hash string) (string, error) {
	if !b.mobileRead || b.eligibility != nil || b.historyAuthorize == nil {
		return "", sourceDenied
	}
	if err := b.historyAuthorize(ctx); err != nil {
		return "", sourceVerificationError(err)
	}
	index := &mobileWorktreeIndex{}
	if b.directory.groupWorktrees {
		var err error
		index, err = b.directory.readWorktrees(ctx)
		if err != nil {
			return "", sourceVerificationError(err)
		}
	}
	_, routes, err := b.directory.groupedWorkspaceSnapshot(ctx, mobileWorkspaceListParams{}, index)
	if err != nil {
		return "", sourceVerificationError(err)
	}
	if routes[hash] == "" {
		return "", sourceDenied
	}
	return routes[hash], nil
}

func (b *mobileBusiness) sourceReview(ctx context.Context, req mobileRequest) (any, error) {
	if !b.control(sourceReviewCapability) {
		return nil, errMobileMethodUnavailable
	}
	var q sourceQuery
	if readMobileParams(req.Params, &q) != nil || !validMobileWorkspaceHash(q.Root) || len(q.Query) > 256 || len(q.Cursor) > 128 || len(q.Path) > 4096 {
		return nil, errMobileDirectoryParams
	}
	if b.endpointID == "" || q.Endpoint != b.endpointID || q.Project != "" && q.Project != q.Root && q.Project != b.endpointID+":"+q.Root {
		return nil, sourceDenied
	}
	switch req.Method {
	case "source_control.review.list":
		switch q.State {
		case "", "opened", "closed", "locked", "merged":
		default:
			return nil, errMobileDirectoryParams
		}
		if q.Number != 0 || q.Version != nil || q.Path != "" {
			return nil, errMobileDirectoryParams
		}
	case "source_control.review.get":
		if q.Number <= 0 || q.Version != nil || q.Path != "" || q.Query != "" || q.State != "" || q.Cursor != "" {
			return nil, errMobileDirectoryParams
		}
	case "source_control.review.diff":
		if q.Number <= 0 || q.Version == nil || q.Query != "" || q.State != "" || q.Path != "" && q.Cursor != "" {
			return nil, errMobileDirectoryParams
		}
	default:
		return nil, errMobileMethodUnavailable
	}
	cwd, err := b.sourceWorkspace(ctx, q.Root)
	if err != nil {
		return nil, err
	}
	if !reviewRoot(cwd) {
		return nil, sourceDenied
	}
	root, err := os.OpenRoot(cwd)
	if err != nil {
		return nil, sourceUnavailable
	}
	defer root.Close()
	info, err := root.Stat(".")
	if err != nil {
		return nil, sourceUnavailable
	}
	checkout := mobileReview{root: root, cwd: cwd, mobileReviewState: &mobileReviewState{directory: info}}
	if !checkout.sameDirectory(info) {
		return nil, sourceDenied
	}
	if checkout.prepareGit(ctx) != nil {
		return nil, sourceUnavailable
	}
	if !checkout.available {
		return nil, sourceNoRepo
	}
	repo, err := checkout.sourceRemote(ctx)
	if err != nil {
		return nil, err
	}
	if err := repo.resolve(ctx); err != nil {
		return nil, err
	}
	account, err := repo.account(ctx)
	if err != nil {
		return nil, err
	}
	scope := mobileCatalogScope{rootHash: "review:" + reviewDigest(
		strconv.FormatInt(account, 10), q.Root, repo.Host, repo.Name, strconv.FormatInt(repo.ID, 10),
		req.Method, q.State, q.Query, strconv.Itoa(q.Number), fmt.Sprint(q.Version),
	)}
	cursor, err := b.directory.cursor(q.Cursor, scope)
	if err != nil {
		return nil, errSourceCursor
	}
	page := 1
	if cursor.native != "" {
		page, err = strconv.Atoi(cursor.native)
		if err != nil || page < 1 {
			return nil, sourceChanged
		}
	}
	next := func() string {
		return b.directory.mobileCursor(mobileCatalogCursor{native: strconv.Itoa(page + 1), scope: scope})
	}
	var out any
	switch req.Method {
	case "source_control.review.list":
		out, err = repo.list(ctx, q, page, next)
	case "source_control.review.get":
		var detail sourceDetail
		detail, _, _, err = repo.readReview(ctx, q.Number, nil)
		out = sourceItem{repo, detail}
	case "source_control.review.diff":
		out, err = repo.diff(ctx, q, page, next)
	}
	if err == errSourceNotFound && q.Number > 0 {
		id := repo.ID
		if err := repo.resolve(ctx); err != nil {
			return nil, err
		}
		if repo.ID != id {
			return nil, sourceDenied
		}
		return nil, sourceChanged
	}
	if err != nil {
		return nil, err
	}
	currentAccount, err := repo.account(ctx)
	if err != nil {
		return nil, err
	}
	if account != currentAccount {
		return nil, sourceDenied
	}
	current, err := b.sourceWorkspace(ctx, q.Root)
	if err != nil {
		return nil, err
	}
	if current != cwd || !checkout.sameDirectory(info) {
		return nil, sourceDenied
	}
	after, err := checkout.sourceRemote(ctx)
	if err != nil {
		return nil, err
	}
	if after.Host != repo.Host || after.Name != repo.Name {
		return nil, sourceChanged
	}
	if err := b.historyAuthorize(ctx); err != nil {
		return nil, sourceVerificationError(err)
	}
	wire, err := json.Marshal(out)
	if err != nil || len(wire) > mobileFrameLimit-16384 {
		return nil, sourceUnavailable
	}
	return out, nil
}

var sourceName = regexp.MustCompile(`^[a-zA-Z0-9_.-]+(/[a-zA-Z0-9_.-]+)+$`)
var sourceHost = regexp.MustCompile(`^[a-z0-9][a-z0-9.-]*(:[0-9]+)?$`)

func (r *mobileReview) sourceRemote(ctx context.Context) (sourceRepo, error) {
	names, err := r.git(ctx, "remote")
	if err != nil {
		return sourceRepo{}, sourceUnavailable
	}
	if names == "" {
		return sourceRepo{}, sourceNoRepo
	}
	name := names
	if strings.Contains(names, "\n") {
		name = ""
		for line := range strings.SplitSeq(names, "\n") {
			if line == "origin" {
				name = line
			}
		}
	}
	if name == "" || strings.HasPrefix(name, "-") {
		return sourceRepo{}, sourceNoRepo
	}
	raw, err := r.git(ctx, "remote", "get-url", "--all", name)
	if err != nil {
		return sourceRepo{}, sourceUnavailable
	}
	if strings.ContainsAny(raw, "\r\n?#%") {
		return sourceRepo{}, sourceNoRepo
	}
	if r.managed != nil {
		push, err := r.git(ctx, "remote", "get-url", "--push", "--all", name)
		if err != nil || raw != push {
			return sourceRepo{}, sourceNoRepo
		}
		track, err := r.git(ctx, "for-each-ref", "--format=%(upstream:remotename)%00%(upstream:remoteref)%00%(push:remotename)%00%(push:remoteref)", r.head.Ref)
		expected := name + "\x00" + r.head.Ref + "\x00" + name + "\x00"
		if err != nil || track != expected && track != expected+r.head.Ref {
			return sourceRepo{}, sourceNoRepo
		}
	}
	if !strings.Contains(raw, "://") {
		host, path, ok := strings.Cut(raw, ":")
		if !ok || strings.Contains(host, "/") {
			return sourceRepo{}, sourceNoRepo
		}
		raw = "ssh://" + host + "/" + path
	}
	u, err := url.Parse(raw)
	if err != nil || u.Scheme != "ssh" && u.Scheme != "https" || u.User != nil && (u.Scheme != "ssh" || u.User.String() != "git") {
		return sourceRepo{}, sourceNoRepo
	}
	host := strings.ToLower(u.Host)
	if u.Scheme == "ssh" {
		host = strings.ToLower(u.Hostname())
		if host == "ssh.github.com" && u.Port() == "443" {
			host = "github.com"
		}
	}
	path := strings.TrimSuffix(strings.Trim(u.Path, "/"), ".git")
	if !sourceHost.MatchString(host) || !sourceName.MatchString(path) || len(path) > 512 {
		return sourceRepo{}, sourceNoRepo
	}
	for part := range strings.SplitSeq(path, "/") {
		if part == "." || part == ".." {
			return sourceRepo{}, sourceNoRepo
		}
	}
	platform := "gitlab"
	if host == "github.com" {
		platform = "github"
		if strings.Count(path, "/") != 1 {
			return sourceRepo{}, sourceNoRepo
		}
	}
	return sourceRepo{Platform: platform, Host: host, Name: path}, nil
}

func sourceCLI(ctx context.Context, bin string, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, bin, args...)
	if cmd.Err != nil {
		return nil, sourceAuth
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return nil, sourceAuth
	}
	cmd.Dir = home
	cmd.Env = []string{"GH_PROMPT_DISABLED=1", "GIT_TERMINAL_PROMPT=0", "NO_COLOR=1", "GH_NO_UPDATE_NOTIFIER=1", "GLAB_CHECK_UPDATE=false"}
	for _, key := range []string{"HOME", "PATH", "SystemRoot", "USERPROFILE", "APPDATA", "XDG_CONFIG_HOME", "GH_CONFIG_DIR", "GLAB_CONFIG_DIR", "HTTPS_PROXY", "NO_PROXY", "SSL_CERT_FILE"} {
		if value, ok := os.LookupEnv(key); ok {
			cmd.Env = append(cmd.Env, key+"="+value)
		}
	}
	out := reviewOutput{limit: 8 << 20}
	diagnostic := reviewOutput{limit: 4096}
	cmd.Stdout = &out
	cmd.Stderr = &diagnostic
	if err := cmd.Run(); err != nil {
		msg := diagnostic.buffer.String()
		switch {
		case strings.Contains(msg, "401"), strings.Contains(msg, "auth login"):
			return nil, sourceAuth
		case strings.Contains(msg, "404"):
			return nil, errSourceNotFound
		case strings.Contains(msg, "403"):
			return nil, sourceDenied
		case strings.Contains(msg, "429"):
			return nil, sourceFailure("source_control_rate_limited")
		default:
			return nil, sourceUnavailable
		}
	}
	return out.buffer.Bytes(), nil
}

func (repo sourceRepo) get(ctx context.Context, path string, result any) error {
	bin := "gh"
	if repo.Platform == "gitlab" {
		bin = "glab"
	}
	body, err := sourceCLI(ctx, bin, "api", "--hostname", repo.Host, "--method", "GET", path)
	if err != nil {
		return err
	}
	if json.Unmarshal(body, result) != nil {
		return sourceUnavailable
	}
	return nil
}

func (repo sourceRepo) account(ctx context.Context) (int64, error) {
	var user struct {
		ID int64 `json:"id"`
	}
	if err := repo.get(ctx, "user", &user); err != nil {
		return 0, err
	}
	if user.ID <= 0 {
		return 0, sourceAuth
	}
	return user.ID, nil
}

func (repo *sourceRepo) resolve(ctx context.Context) error {
	path := "repos/" + repo.Name
	if repo.Platform == "gitlab" {
		for _, kv := range [][2]string{{"api_host", repo.Host}, {"api_protocol", "https"}} {
			v, err := sourceCLI(ctx, "glab", "config", "get", kv[0], "--global", "--host", repo.Host)
			if err != nil || strings.TrimSpace(string(v)) != kv[1] {
				return sourceAuth
			}
		}
		path = "projects/" + url.PathEscape(repo.Name)
	}
	var remote struct {
		ID        int64  `json:"id"`
		FullName  string `json:"full_name"`
		Namespace string `json:"path_with_namespace"`
	}
	if err := repo.get(ctx, path, &remote); err != nil {
		return err
	}
	name := remote.FullName
	if repo.Platform == "gitlab" {
		name = remote.Namespace
	}
	if remote.ID <= 0 || !strings.EqualFold(name, repo.Name) {
		return sourceDenied
	}
	repo.ID = remote.ID
	return nil
}
