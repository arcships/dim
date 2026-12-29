package main

import (
	"context"
	"encoding/json"
	"fmt"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"
)

type sourceSHA struct {
	SHA  string `json:"sha"`
	Ref  string `json:"ref"`
	Repo struct {
		ID int64 `json:"id"`
	} `json:"repo"`
}

type sourceRecord struct {
	Number  int    `json:"number"`
	IID     int    `json:"iid"`
	Title   string `json:"title"`
	State   string `json:"state"`
	Updated string `json:"updated_at"`
	Merged  string `json:"merged_at"`
	HTML    string `json:"html_url"`
	Web     string `json:"web_url"`
	User    struct {
		Login string `json:"login"`
	} `json:"user"`
	Author struct {
		Username string `json:"username"`
	} `json:"author"`
	Body        string    `json:"body"`
	Description string    `json:"description"`
	Base        sourceSHA `json:"base"`
	Head        sourceSHA `json:"head"`
	Changed     int       `json:"changed_files"`
	Project     int64     `json:"target_project_id"`
	Source      string    `json:"source_branch"`
	Target      string    `json:"target_branch"`
	SHA         string    `json:"sha"`
}

func (repo sourceRepo) prefix() string {
	if repo.Platform == "github" {
		return "repos/" + repo.Name + "/pulls"
	}
	return fmt.Sprintf("projects/%d/merge_requests", repo.ID)
}

func (repo sourceRepo) entry(row sourceRecord) (sourceEntry, error) {
	e := sourceEntry{Number: row.Number, Title: row.Title, State: row.State, Updated: row.Updated, URL: row.HTML, Author: row.User.Login}
	segment := "/pull/"
	if repo.Platform == "github" {
		if row.Base.Repo.ID != repo.ID {
			return e, sourceDenied
		}
		if row.State == "open" {
			e.State = "opened"
		} else if row.Merged != "" {
			e.State = "merged"
		}
	} else {
		if row.Project != repo.ID {
			return e, sourceDenied
		}
		e.Number, e.URL, e.Author = row.IID, row.Web, row.Author.Username
		segment = "/-/merge_requests/"
	}
	switch e.State {
	case "opened", "closed", "merged", "locked":
	default:
		return e, sourceUnavailable
	}
	if e.Number <= 0 || !strings.EqualFold(e.URL, "https://"+repo.Host+"/"+repo.Name+segment+strconv.Itoa(e.Number)) {
		return e, sourceDenied
	}
	return e, nil
}

func (repo sourceRepo) list(ctx context.Context, q sourceQuery, page int, next func() string) (sourcePage, error) {
	out := sourcePage{Repository: repo, Entries: []sourceEntry{}}
	query := strings.TrimSpace(q.Query)
	state := q.State
	if repo.Platform == "github" && state == "locked" {
		return out, nil
	}
	var rows []sourceRecord
	if n, err := strconv.Atoi(strings.TrimLeft(query, "#!")); err == nil && n > 0 {
		var one sourceRecord
		if err := repo.get(ctx, repo.prefix()+"/"+strconv.Itoa(n), &one); err != nil {
			if err == errSourceNotFound {
				id := repo.ID
				if err := repo.resolve(ctx); err != nil {
					return out, err
				}
				if id != repo.ID {
					return out, sourceDenied
				}
				return out, nil
			}
			return out, err
		}
		if repo.Platform == "github" && one.Number != n || repo.Platform == "gitlab" && one.IID != n {
			return out, sourceDenied
		}
		rows = []sourceRecord{one}
		query = ""
	} else {
		if repo.Platform == "github" {
			switch state {
			case "":
				state = "all"
			case "opened":
				state = "open"
			case "merged":
				state = "closed"
			}
		}
		path := fmt.Sprintf("%s?per_page=%d&page=%d", repo.prefix(), sourceReviewPageSize, page)
		if state != "" {
			path += "&state=" + state
		}
		if repo.Platform == "github" {
			path += "&sort=updated&direction=desc"
		} else {
			path += "&scope=all&order_by=updated_at"
		}
		if err := repo.get(ctx, path, &rows); err != nil {
			return out, err
		}
		if rows == nil || len(rows) > sourceReviewPageSize {
			return out, sourceUnavailable
		}
		if len(rows) == sourceReviewPageSize {
			out.Next = next()
		}
	}
	for _, row := range rows {
		e, err := repo.entry(row)
		if err != nil {
			return out, err
		}
		if (q.State == "" || e.State == q.State) && strings.Contains(strings.ToLower(e.Title), strings.ToLower(query)) {
			out.Entries = append(out.Entries, e)
		}
	}
	return out, nil
}

var sourceCommit = regexp.MustCompile(`^[0-9a-f]{40}$`)

type sourceLabVersion struct {
	ID    int64           `json:"id"`
	Base  string          `json:"base_commit_sha"`
	Head  string          `json:"head_commit_sha"`
	Start string          `json:"start_commit_sha"`
	Size  json.RawMessage `json:"real_size"`
	State string          `json:"state"`
	Diffs []sourceChange  `json:"diffs"`
}

func (repo sourceRepo) readReview(ctx context.Context, n int, expected *sourceVersion) (sourceDetail, []sourceChange, bool, error) {
	var d sourceDetail
	path := repo.prefix() + "/" + strconv.Itoa(n)
	var record struct {
		sourceRecord
		MergeableState string `json:"mergeable_state"`
		DetailedStatus string `json:"detailed_merge_status"`
		Pipeline       struct {
			SHA    string `json:"sha"`
			Status string `json:"status"`
		} `json:"head_pipeline"`
	}
	if err := repo.get(ctx, path, &record); err != nil {
		return d, nil, false, err
	}
	entry, err := repo.entry(record.sourceRecord)
	if err != nil || entry.Number != n {
		return d, nil, false, sourceDenied
	}
	d.sourceEntry = entry
	var changes []sourceChange
	complete := false
	if repo.Platform == "github" {
		d.Description, d.Source, d.Target = record.Body, record.Head.Ref, record.Base.Ref
		if !sourceCommit.MatchString(record.Base.SHA) || !sourceCommit.MatchString(record.Head.SHA) {
			return d, nil, false, sourceUnavailable
		}
		comparison := "repos/" + repo.Name + "/compare/" + record.Base.SHA + "..." + record.Head.SHA + "?per_page=1"
		if expected == nil {
			comparison += "&page=2"
		}
		var result struct {
			Base      sourceSHA      `json:"base_commit"`
			MergeBase sourceSHA      `json:"merge_base_commit"`
			Files     []sourceChange `json:"files"`
		}
		if err := repo.get(ctx, comparison, &result); err != nil {
			return d, nil, false, err
		}
		if result.Base.SHA != record.Base.SHA {
			return d, nil, false, sourceChanged
		}
		d.Version = sourceVersion{Platform: repo.Platform, Base: result.MergeBase.SHA, Head: record.Head.SHA, Target: d.Target}
		if expected == nil {
			d.Merge = sourceStatus.FindString(record.MergeableState)
			d.Checks, d.Review = repo.githubStatus(ctx, path, record.Head.SHA)
		}
		changes = result.Files
		complete = len(changes) == record.Changed
	} else {
		d.Description, d.Source, d.Target = record.Description, record.Source, record.Target
		if expected == nil && sourceCommit.MatchString(record.SHA) {
			d.Merge = sourceStatus.FindString(record.DetailedStatus)
			if record.Pipeline.SHA == record.SHA {
				d.Checks = sourceStatus.FindString(record.Pipeline.Status)
			}
			d.Review = repo.gitlabApprovals(ctx, path, n, record.SHA)
		}
		var versions []sourceLabVersion
		if err := repo.get(ctx, path+"/versions?per_page=1", &versions); err != nil {
			return d, nil, false, err
		}
		if len(versions) != 1 || versions[0].ID <= 0 || !sourceCommit.MatchString(versions[0].Start) {
			return d, nil, false, sourceUnavailable
		}
		v := versions[0]
		if record.SHA != v.Head {
			return d, nil, false, sourceChanged
		}
		d.Version = sourceVersion{Platform: repo.Platform, Base: v.Base, Head: v.Head, Target: d.Target, ID: v.ID, Start: v.Start}
		if expected != nil && *expected == d.Version {
			var result sourceLabVersion
			if err := repo.get(ctx, path+"/versions/"+strconv.FormatInt(v.ID, 10), &result); err != nil {
				return d, nil, false, err
			}
			if result.ID != v.ID || result.Base != v.Base || result.Head != v.Head || result.Start != v.Start {
				return d, nil, false, sourceChanged
			}
			changes = result.Diffs
			count := strconv.Itoa(len(changes))
			complete = result.State == "collected" && (string(result.Size) == count || string(result.Size) == strconv.Quote(count))
		}
	}
	if d.Target == "" || d.Source == "" || !sourceCommit.MatchString(d.Version.Base) || !sourceCommit.MatchString(d.Version.Head) {
		return d, nil, false, sourceUnavailable
	}
	if expected != nil && (*expected != d.Version || changes == nil) {
		return d, nil, false, sourceChanged
	}
	return d, changes, complete, nil
}

var sourceStatus = regexp.MustCompile(`^[a-z][a-z0-9_]{0,63}$`)

const sourceStatusWait = 3 * time.Second

func (repo sourceRepo) gitlabApprovals(ctx context.Context, path string, n int, head string) string {
	var approvals struct {
		IID       int    `json:"iid"`
		Project   int64  `json:"project_id"`
		SHA       string `json:"sha"`
		Approved  bool   `json:"approved"`
		Reviewers []struct {
			User struct {
				ID int64 `json:"id"`
			} `json:"user"`
		} `json:"approved_by"`
		Left int `json:"approvals_left"`
	}
	ctx, cancel := context.WithTimeout(ctx, sourceStatusWait)
	defer cancel()
	if repo.get(ctx, path+"/approvals", &approvals) != nil || approvals.IID != n || approvals.Project != repo.ID ||
		approvals.SHA != "" && approvals.SHA != head {
		return ""
	}
	if approvals.Left > 0 && !approvals.Approved {
		return "review_required"
	}
	if approvals.Approved && approvals.Left == 0 {
		for _, reviewer := range approvals.Reviewers {
			if reviewer.User.ID > 0 {
				return "approved"
			}
		}
	}
	return ""
}

func (repo sourceRepo) githubStatus(ctx context.Context, path, head string) (string, string) {
	var reviews []struct {
		Commit string `json:"commit_id"`
		State  string `json:"state"`
		User   struct {
			ID int64 `json:"id"`
		} `json:"user"`
	}
	var checks struct {
		Count *int `json:"total_count"`
		Runs  []struct {
			Head       string `json:"head_sha"`
			State      string `json:"status"`
			Conclusion string `json:"conclusion"`
		} `json:"check_runs"`
	}
	var status struct {
		SHA   string `json:"sha"`
		State string `json:"state"`
		Count *int   `json:"total_count"`
	}
	commit := "repos/" + repo.Name + "/commits/" + head
	ctx, cancel := context.WithTimeout(ctx, sourceStatusWait)
	defer cancel()
	var requests sync.WaitGroup
	var statusErr, checksErr, reviewsErr error
	requests.Go(func() { statusErr = repo.get(ctx, commit+"/status?per_page=1", &status) })
	requests.Go(func() { checksErr = repo.get(ctx, commit+"/check-runs?per_page=100", &checks) })
	requests.Go(func() { reviewsErr = repo.get(ctx, path+"/reviews?per_page=100", &reviews) })
	requests.Wait()
	review := ""
	if reviewsErr == nil && len(reviews) < 100 {
		latest := make(map[int64]string)
		for _, row := range reviews {
			if row.User.ID <= 0 {
				continue
			}
			switch row.State {
			case "DISMISSED":
				delete(latest, row.User.ID)
			case "CHANGES_REQUESTED":
				latest[row.User.ID] = row.State
			case "APPROVED":
				if row.Commit == head {
					latest[row.User.ID] = row.State
				} else {
					delete(latest, row.User.ID)
				}
			}
		}
		for _, state := range latest {
			if state == "CHANGES_REQUESTED" {
				review = "changes_requested"
				break
			}
			review = "approved"
		}
	}
	if statusErr != nil || checksErr != nil || status.SHA != head || status.Count == nil || *status.Count < 0 ||
		checks.Count == nil || checks.Runs == nil || *checks.Count != len(checks.Runs) {
		return "", review
	}
	result := ""
	if *status.Count > 0 {
		switch status.State {
		case "success", "pending", "failure", "error":
			result = status.State
		default:
			return "", review
		}
	}
	for _, run := range checks.Runs {
		if run.Head != head {
			return "", review
		}
		if result == "failure" || result == "error" {
			continue
		}
		switch run.State {
		case "queued", "in_progress", "waiting", "pending", "requested":
			result = "pending"
		case "completed":
			switch run.Conclusion {
			case "failure", "cancelled", "timed_out", "action_required", "startup_failure", "stale":
				result = "failure"
			case "success", "neutral", "skipped":
				if result == "" {
					result = "success"
				}
			default:
				return "", review
			}
		default:
			return "", review
		}
	}
	return result, review
}

type sourceChange struct {
	Filename  string  `json:"filename"`
	Previous  string  `json:"previous_filename"`
	Status    string  `json:"status"`
	Patch     *string `json:"patch"`
	Additions *int    `json:"additions"`
	Deletions *int    `json:"deletions"`
	Old       string  `json:"old_path"`
	New       string  `json:"new_path"`
	Diff      *string `json:"diff"`
	Created   bool    `json:"new_file"`
	Deleted   bool    `json:"deleted_file"`
	Renamed   bool    `json:"renamed_file"`
	Collapsed bool    `json:"collapsed"`
	Large     bool    `json:"too_large"`
}
type sourcePatch struct {
	Kind      string `json:"kind"`
	Text      string `json:"text,omitempty"`
	Truncated bool   `json:"truncated,omitempty"`
}
type sourceFile struct {
	Path      string      `json:"path"`
	OldPath   string      `json:"oldPath,omitempty"`
	Change    string      `json:"change"`
	Additions *int        `json:"additions,omitempty"`
	Deletions *int        `json:"deletions,omitempty"`
	Patch     sourcePatch `json:"patch"`
}
type sourceFiles struct {
	Kind     string        `json:"kind"`
	Version  sourceVersion `json:"version"`
	Files    []sourceFile  `json:"files"`
	Complete bool          `json:"complete"`
	Next     string        `json:"nextCursor,omitempty"`
}
type sourceSingle struct {
	Kind    string        `json:"kind"`
	Version sourceVersion `json:"version"`
	File    sourceFile    `json:"file"`
}

func (repo sourceRepo) diff(ctx context.Context, q sourceQuery, page int, next func() string) (any, error) {
	d, changes, complete, err := repo.readReview(ctx, q.Number, q.Version)
	if err != nil {
		return nil, err
	}
	out := sourceFiles{Kind: "files", Version: d.Version, Files: []sourceFile{}, Complete: complete}
	start := (page - 1) * sourceReviewPageSize
	if start > len(changes) {
		return nil, sourceChanged
	}
	seen := make(map[string]bool)
	var selected *sourceFile
	for i, row := range changes {
		path := row.Filename
		if repo.Platform == "gitlab" {
			path = row.New
		}
		if path == "" || len(path) > 4096 || seen[path] {
			return nil, sourceUnavailable
		}
		seen[path] = true
		if q.Path != "" {
			if q.Path != path {
				continue
			}
		} else if i < start || i >= start+sourceReviewPageSize {
			continue
		}
		file := sourceFile{Path: path, Change: "modified", Additions: row.Additions, Deletions: row.Deletions, Patch: sourcePatch{Kind: "withheld"}}
		patch := row.Patch
		if repo.Platform == "gitlab" {
			patch = row.Diff
		}
		switch {
		case row.Status == "added" || row.Created:
			file.Change = "added"
		case row.Status == "removed" || row.Deleted:
			file.Change = "deleted"
		case row.Status == "renamed" || row.Renamed:
			file.Change = "renameChanged"
			file.OldPath = row.Previous
			if repo.Platform == "gitlab" {
				file.OldPath = row.Old
			}
			if patch != nil && *patch == "" && !row.Collapsed && !row.Large {
				file.Change = "renamePure"
			}
		}
		if q.Path != "" {
			switch {
			case row.Collapsed || row.Large || patch == nil:
				file.Patch.Kind = "unavailable"
			case *patch == "":
				file.Patch.Kind = "empty"
			default:
				text := *patch
				const maxPatchBytes = 128 << 10
				if len(text) > maxPatchBytes {
					text = text[:maxPatchBytes]
					text = text[:strings.LastIndex(text, "\n")+1]
					file.Patch.Truncated = text != ""
				}
				if text == "" {
					file.Patch.Kind = "unavailable"
				} else {
					file.Patch.Kind = "ready"
					file.Patch.Text = text
				}
			}
			selected = &file
		} else {
			out.Files = append(out.Files, file)
		}
	}
	if q.Path != "" {
		if selected == nil {
			return nil, sourceDenied
		}
		return sourceSingle{"file", d.Version, *selected}, nil
	}
	if start+len(out.Files) < len(changes) {
		out.Next = next()
	}
	return out, nil
}
