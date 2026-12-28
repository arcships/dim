package main

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"os"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

type reviewComparison struct {
	Version  string        `json:"version"`
	Base     *reviewBranch `json:"base"`
	Expected string        `json:"expectedComparisonBase"`
}

type reviewChange struct {
	Path      string `json:"path"`
	Status    string `json:"status"`
	Additions *int   `json:"additions,omitempty"`
	Deletions *int   `json:"deletions,omitempty"`
	Binary    bool   `json:"binary,omitempty"`
	Conflict  bool   `json:"conflict,omitempty"`
	index     string
}

type reviewDiff struct {
	Base       string         `json:"baseRef,omitempty"`
	Comparison string         `json:"comparisonBase"`
	Files      []reviewChange `json:"files"`
	Patch      *string        `json:"patch,omitempty"`
	Truncated  bool           `json:"truncated"`
	Revision   string         `json:"revision"`
}

func (r *mobileReview) sourceBranch(ctx context.Context) (reviewBranch, error) {
	out, err := r.git(ctx, "worktree", "list", "--porcelain", "-z")
	if err != nil {
		return reviewBranch{}, err
	}
	for section := range strings.SplitSeq(out, "\x00\x00") {
		fields := strings.Split(section, "\x00")
		if len(fields) < 3 || fields[0] != "worktree "+r.managed.source || !strings.HasPrefix(fields[2], "branch refs/heads/") {
			continue
		}
		return reviewBranch{strings.TrimPrefix(fields[2], "branch "), strings.TrimPrefix(fields[1], "HEAD ")}, nil
	}
	return reviewBranch{}, errMobileReviewOffline
}

func (r *mobileReview) comparison(ctx context.Context, p mobileReviewRequest) (string, error) {
	if r.head.Commit == "" {
		return "", errMobileReviewOffline
	}
	var choice reviewComparison
	if p.Checkout != nil {
		if readMobileParams(p.Checkout, &choice) != nil || (p.Mode == "branch") != (choice.Base != nil) || (p.Path != "") != (choice.Expected != "") {
			return "", errMobileDirectoryParams
		}
		if choice.Version != r.version() {
			return "", errMobileCheckoutChanged
		}
	} else if r.head.Ref != "refs/heads/"+r.managed.branch {
		return "", errMobileCheckoutChanged
	}
	var base reviewBranch
	comparison := r.head.Commit
	switch p.Mode {
	case "working_tree":
	case "branch":
		if choice.Base != nil {
			branches, _, _, err := r.branches(ctx)
			if err != nil {
				return "", err
			}
			if !slices.Contains(branches, *choice.Base) {
				return "", errMobileCheckoutChanged
			}
			base = *choice.Base
		} else {
			var err error
			base, err = r.sourceBranch(ctx)
			if err != nil {
				return "", err
			}
		}
		merge, err := r.git(ctx, "merge-base", "--all", base.Tip, r.head.Commit)
		if err != nil || merge == "" || strings.ContainsRune(merge, '\n') {
			return "", errMobileReviewOffline
		}
		comparison = merge
	default:
		return "", errMobileDirectoryParams
	}
	if choice.Expected != "" && choice.Expected != comparison {
		return "", errMobileCheckoutChanged
	}
	if r.base != base {
		clear(r.pages)
		r.base = base
	}
	return comparison, nil
}

func (r *mobileReview) changes(ctx context.Context, base string) ([]reviewChange, bool, error) {
	raw, more, err := r.runGit(ctx, reviewGitLimit, "diff", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames", "--ignore-submodules=all", "--raw", "--numstat", "--no-abbrev", "-z", base, "--", ".")
	if err != nil {
		return nil, false, err
	}
	changes := map[string]reviewChange{}
	fields := strings.Split(raw, "\x00")
	for i := 0; i < len(fields)-1; i++ {
		if strings.HasPrefix(fields[i], ":") {
			parts := strings.Fields(fields[i])
			i++
			if len(parts) < 5 || i >= len(fields)-1 || !reviewPath(fields[i]) {
				continue
			}
			name := fields[i]
			status := "modified"
			switch parts[len(parts)-1] {
			case "A":
				status = "added"
			case "D":
				status = "deleted"
			}
			changes[name] = reviewChange{Path: name, Status: status, index: parts[3]}
		} else {
			parts := strings.SplitN(fields[i], "\t", 3)
			if len(parts) != 3 {
				continue
			}
			item, ok := changes[parts[2]]
			if !ok {
				continue
			}
			if parts[0] == "-" {
				item.Binary = true
			} else {
				a, _ := strconv.Atoi(parts[0])
				d, _ := strconv.Atoi(parts[1])
				item.Additions = &a
				item.Deletions = &d
			}
			changes[item.Path] = item
		}
	}
	status, cut, err := r.runGit(ctx, reviewGitLimit, "status", "--porcelain=v2", "-z", "--no-renames", "--untracked-files=all", "--ignore-submodules=all", "--", ".")
	if err != nil {
		return nil, false, err
	}
	entries := strings.Split(status, "\x00")
	for _, row := range entries[:len(entries)-1] {
		switch {
		case strings.HasPrefix(row, "? ") && reviewPath(row[2:]):
			if _, found := changes[row[2:]]; !found {
				changes[row[2:]] = reviewChange{Path: row[2:], Status: "untracked"}
			}
		case strings.HasPrefix(row, "u "):
			parts := strings.SplitN(row, " ", 11)
			if len(parts) == 11 && reviewPath(parts[10]) {
				file := changes[parts[10]]
				file.Path = parts[10]
				file.Status = "modified"
				file.Conflict = true
				file.index = strings.Join(parts[7:10], ":")
				changes[file.Path] = file
			}
		case strings.HasPrefix(row, "1 "):
			parts := strings.SplitN(row, " ", 9)
			if len(parts) != 9 {
				continue
			}
			file, found := changes[parts[8]]
			if !found {
				if base != r.head.Commit || !reviewPath(parts[8]) {
					continue
				}
				file = reviewChange{Path: parts[8], Status: "modified"}
			}
			file.index = parts[7]
			changes[file.Path] = file
		}
	}
	files := make([]reviewChange, 0, len(changes))
	for _, change := range changes {
		if info, err := r.entry(change.Path); err == nil && info.Mode().IsRegular() || errors.Is(err, os.ErrNotExist) {
			files = append(files, change)
		}
	}
	slices.SortFunc(files, func(a, b reviewChange) int { return strings.Compare(a.Path, b.Path) })
	return files, more || cut, nil
}

func (r *mobileReview) diff(ctx context.Context, p mobileReviewRequest) (reviewDiff, error) {
	result := reviewDiff{Files: []reviewChange{}}
	base, err := r.comparison(ctx, p)
	if err != nil {
		return result, err
	}
	result.Base, result.Comparison = r.base.Ref, base
	files, cut, err := r.changes(ctx, base)
	if err != nil {
		return result, err
	}
	if p.Path == "" {
		h := sha256.New()
		fmt.Fprint(h, base)
		size := 0
		for _, file := range files {
			size += len(file.Path) + 128
			if size > reviewPageBytes {
				cut = true
				break
			}
			fmt.Fprintf(h, "%s\x00%s\x00%s\x00", file.Path, file.Status, file.index)
			if info, err := r.entry(file.Path); err == nil {
				fmt.Fprintf(h, "%d:%d\x00", info.Size(), info.ModTime().UnixNano())
			}
			result.Files = append(result.Files, file)
		}
		result.Revision = fmt.Sprintf("%x", h.Sum(nil))
		result.Truncated = cut
	} else {
		i := slices.IndexFunc(files, func(c reviewChange) bool { return c.Path == p.Path })
		if i < 0 {
			return result, errMobileReviewChanged
		}
		item := files[i]
		if item.Status == "untracked" && !r.files {
			return result, errMobileReviewDenied
		}
		patch := ""
		hash := "deleted"
		if item.Status != "deleted" {
			content, err := r.readFile(mobileReviewRequest{Path: p.Path})
			if err != nil {
				return result, err
			}
			hash = content.Revision
			if item.Status == "untracked" {
				patch = untrackedPatch(content)
				result.Truncated = content.Truncated || len(patch) > reviewPageBytes
				if len(patch) > reviewPageBytes {
					patch = patch[:reviewPageBytes]
				}
			}
		}
		if item.Status != "untracked" {
			patch, result.Truncated, err = r.runGit(ctx, reviewPageBytes, "diff", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames", "--ignore-submodules=all", base, "--", p.Path)
			if err != nil {
				return result, err
			}
		}
		if !utf8.ValidString(patch) {
			patch = strings.ToValidUTF8(patch, "�")
		}
		result.Patch = &patch
		result.Revision = reviewDigest(base, item.index, hash)
	}
	if p.Expected != "" && result.Revision != p.Expected {
		return result, errMobileReviewChanged
	}
	return result, nil
}

func untrackedPatch(content reviewFile) string {
	if content.Kind == "binary" {
		return "Binary files /dev/null and b/" + content.Path + " differ\n"
	}
	header := "--- /dev/null\n+++ b/" + content.Path + "\n"
	if content.Text == "" {
		return header
	}
	text := strings.TrimSuffix(content.Text, "\n")
	return fmt.Sprintf("%s@@ -0,0 +1,%d @@\n+%s\n", header, 1+strings.Count(text, "\n"), strings.ReplaceAll(text, "\n", "\n+"))
}
