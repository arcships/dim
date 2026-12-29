package main

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/google/uuid"
)

const (
	mobileGitStatusCapability       = "session_git_status_v1"
	mobileWorkspaceReviewCapability = "session_workspace_review_v1"
)

var (
	errMobileCheckoutChanged = errors.New("The working directory or comparison base changed. Refresh this view.")
	errMobileReviewChanged   = errors.New("The workspace has changed. Reload this view.")
	errMobileReviewOffline   = errors.New("The session's workspace is unavailable.")
	errMobileReviewPending   = errors.New("Wait for this session to finish loading.")
	errMobileReviewDenied    = errors.New("This file is unavailable for review.")
)

type mobileReviewRequest struct {
	mobileSessionRef
	EndpointID string          `json:"endpointId"`
	ProjectID  string          `json:"projectId"`
	Checkout   json.RawMessage `json:"checkout"`
	Mode       string          `json:"mode"`
	Path       string          `json:"path"`
	Directory  string          `json:"directoryPath"`
	Query      string          `json:"query"`
	Cursor     string          `json:"cursor"`
	Offset     int             `json:"offset"`
	Expected   string          `json:"expectedRevision"`
}

type mobileReviewState struct {
	directory  os.FileInfo
	envVersion uint64
	identity   string
	head       reviewHead
	base       reviewBranch
	pages      map[string]reviewPage
}

type reviewPage struct {
	revision string
	next     int
}

type mobileReview struct {
	*mobileReviewState
	root      *os.Root
	cwd       string
	managed   *mobileWorktreeOrigin
	gitArgs   []string
	available bool
	files     bool
}

func (b *mobileBusiness) reviewTarget(ctx context.Context) (uint64, error) {
	var current struct {
		Envs []struct {
			Target string `json:"target"`
			Cwd    string `json:"cwd"`
			Online bool   `json:"online"`
		} `json:"envs"`
		Default string `json:"defaultEnv"`
		Version uint64 `json:"version"`
	}
	if b.call(ctx, "session.env.get", mobileSessionRef{b.active.SessionID}, &current) == nil && current.Default == "local" {
		for _, env := range current.Envs {
			if env.Target == "local" && env.Online && env.Cwd == b.active.cwd {
				return current.Version, nil
			}
		}
	}
	return 0, errMobileReviewOffline
}

func (b *mobileBusiness) workspaceReview(ctx context.Context, request mobileRequest) (any, error) {
	if !b.mobileRead || b.eligibility != nil || b.historyAuthorize == nil || b.historyAuthorize(ctx) != nil {
		return nil, errMobileControlDenied
	}
	var p mobileReviewRequest
	if readMobileParams(request.Params, &p) != nil || p.SessionID == "" || p.Offset < 0 || p.Expected != "" && !validMobileWorkspaceHash(p.Expected) {
		return nil, errMobileDirectoryParams
	}
	ordinary := p.Checkout != nil
	if request.Method == "session.git.status" || ordinary {
		if !b.control(mobileGitStatusCapability) {
			return nil, errMobileMethodUnavailable
		}
	} else if !b.control(mobileWorkspaceReviewCapability) {
		return nil, errMobileMethodUnavailable
	}
	if ordinary && request.Method != "session.git.diff" && string(p.Checkout) != "true" {
		return nil, errMobileDirectoryParams
	}
	a := b.active
	if a == nil || a.ended || a.SessionID != p.SessionID {
		return nil, errMobileReviewPending
	}
	if b.endpointID == "" || a.endpointID != "" && a.endpointID != b.endpointID || p.EndpointID != "" && p.EndpointID != b.endpointID || !filepath.IsAbs(a.cwd) {
		return nil, errMobileReviewOffline
	}
	r := mobileReview{cwd: a.cwd}
	if index := b.directory.worktrees; index != nil {
		if tree, ok := index.byRoot[a.cwd]; ok && slices.Contains(tree.sessions, p.SessionID) {
			r.managed = &tree
		}
	}
	if !ordinary && r.managed == nil {
		return nil, errMobileReviewOffline
	}
	if p.ProjectID != "" {
		hash, _ := mobileWorkspaceIdentity(a.cwd)
		project := strings.TrimPrefix(p.ProjectID, b.endpointID+":")
		if project != hash {
			if r.managed == nil {
				return nil, errMobileControlDenied
			}
			parent, _ := mobileWorkspaceIdentity(r.managed.parent)
			if project != parent {
				return nil, errMobileControlDenied
			}
		}
	}
	version, err := b.reviewTarget(ctx)
	if err != nil {
		return nil, err
	}
	if b.control(mobileSessionToolsCapability) {
		methods, err := b.sessionMethods(ctx, p.SessionID)
		if err != nil {
			return nil, err
		}
		r.files = slices.Contains(methods, mobileSessionMethod{Name: "session.files.search"})
	}
	if !r.files && (request.Method == "session.workspace.files.list" || request.Method == "session.workspace.files.read") {
		return nil, errMobileReviewDenied
	}
	if !reviewRoot(a.cwd) {
		return nil, errMobileReviewDenied
	}
	root, err := os.OpenRoot(a.cwd)
	if err != nil {
		return nil, errMobileReviewOffline
	}
	defer root.Close()
	r.root = root
	dir, err := root.Stat(".")
	if err != nil || !r.sameDirectory(dir) {
		return nil, errMobileReviewOffline
	}
	if a.review == nil {
		a.review = &mobileReviewState{directory: dir, envVersion: version, pages: make(map[string]reviewPage)}
	}
	r.mobileReviewState = a.review
	if version != r.envVersion || !os.SameFile(dir, r.directory) {
		clear(r.pages)
		return nil, errMobileCheckoutChanged
	}
	if err := r.prepareGit(ctx); err != nil {
		return nil, err
	}
	head, err := r.readHead(ctx)
	if err != nil {
		return nil, err
	}
	changed := r.identity != "" && (head != r.head || !r.sameBase(ctx))
	if changed || r.identity == "" {
		r.identity = uuid.NewString()
		r.head = head
		r.base = reviewBranch{}
		clear(r.pages)
		if changed && request.Method != "session.git.status" {
			return nil, errMobileCheckoutChanged
		}
	}
	var result any
	switch request.Method {
	case "session.git.status":
		result, err = r.status(ctx, ordinary, b)
	case "session.git.diff":
		result, err = r.diff(ctx, p)
	case "session.workspace.files.list", "session.workspace.files.read":
		if request.Method == "session.workspace.files.read" {
			var file reviewFile
			file, err = r.readFile(p)
			if err == nil {
				err = r.page("file:"+p.Path, p, file.Revision, p.Offset, file.Next)
				result = file
			}
		} else {
			var search *mobileSearchResults
			if p.Query != "" {
				if strings.TrimSpace(p.Query) == "" || len(p.Query) > 512 || strings.ContainsRune(p.Query, 0) {
					return nil, errMobileDirectoryParams
				}
				search, err = b.searchSessionFiles(ctx, p.mobileSessionRef, p.Query)
				if err != nil {
					return nil, err
				}
			}
			result, err = r.listFiles(ctx, p, search)
		}
	}
	if err != nil {
		return nil, err
	}
	if b.historyAuthorize(ctx) != nil {
		return nil, errMobileControlDenied
	}
	current, err := b.reviewTarget(ctx)
	if err != nil {
		return nil, err
	}
	if current != version || !r.sameDirectory(dir) {
		clear(r.pages)
		return nil, errMobileCheckoutChanged
	}
	after, err := r.readHead(ctx)
	if err != nil || after != head || !r.sameBase(ctx) {
		clear(r.pages)
		return nil, errMobileCheckoutChanged
	}
	return result, nil
}

func (r *mobileReview) sameDirectory(dir os.FileInfo) bool {
	live, err := os.Lstat(r.cwd)
	return err == nil && live.IsDir() && os.SameFile(dir, live)
}

func reviewDigest(fields ...string) string {
	h := sha256.New()
	for _, field := range fields {
		fmt.Fprintf(h, "%d:%s", len(field), field)
	}
	return fmt.Sprintf("%x", h.Sum(nil))
}

func (r *mobileReview) version() string {
	return reviewDigest(r.identity, r.head.Commit, r.head.Ref)
}

func (r *mobileReview) page(key string, p mobileReviewRequest, revision string, offset, next int) error {
	prior, found := r.pages[key]
	ambiguous := offset == 0 && found && prior.revision != revision && prior.next == next
	if p.Expected != "" && p.Expected != revision || p.Expected == "" && (ambiguous || offset > 0 && (!found || prior.revision != revision || prior.next != offset)) {
		delete(r.pages, key)
		return errMobileReviewChanged
	}
	if next == 0 {
		delete(r.pages, key)
	} else {
		if len(r.pages) >= 64 {
			clear(r.pages)
		}
		r.pages[key] = reviewPage{revision, next}
	}
	return nil
}
