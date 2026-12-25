package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	reviewPageBytes   = 128 << 10
	reviewFileLimit   = 32 << 20
	reviewListLimit   = 10000
	reviewListPage    = 100
	reviewSearchLimit = 50
)

type mobileSearchResults struct {
	Candidates []struct {
		Path string `json:"relativePath"`
		Dir  bool   `json:"dir"`
	} `json:"candidates"`
}

func (b *mobileBusiness) searchSessionFiles(ctx context.Context, ref mobileSessionRef, query string) (*mobileSearchResults, error) {
	var reply mobileSearchResults
	err := b.call(ctx, "session.files.search", struct {
		mobileSessionRef
		Query string `json:"query"`
		Limit int    `json:"limit"`
	}{ref, query, reviewSearchLimit}, &reply)
	return &reply, err
}

func reviewRoot(cwd string) bool {
	absolute, err := filepath.EvalSymlinks(cwd)
	if err != nil {
		return false
	}
	for segment := range strings.SplitSeq(strings.ToLower(filepath.ToSlash(absolute)), "/") {
		switch segment {
		case ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker", ".gcloud", ".git", ".password-store", "keychains":
			return false
		}
	}
	return true
}

func reviewPath(name string) bool {
	if len(name) > 1024 || !fs.ValidPath(name) || strings.ContainsAny(name, "\\\x00:\r\n") || !filepath.IsLocal(filepath.FromSlash(name)) {
		return false
	}
	for segment := range strings.SplitSeq(strings.ToLower(name), "/") {
		if strings.HasPrefix(segment, ".") {
			return false
		}
		switch segment {
		case "credentials", "credentials.json", "secrets", "secrets.json", "id_rsa", "id_dsa", "id_ed25519", "id_ecdsa", "authorized_keys", "keychain", "kubeconfig", "auth.json", "token.json", "service-account.json":
			return false
		}
		switch path.Ext(segment) {
		case ".key", ".p12", ".pfx", ".pem", ".jks", ".keystore", ".kdbx":
			return false
		}
	}
	return true
}

func (r *mobileReview) entry(name string) (os.FileInfo, error) {
	if !reviewPath(name) {
		return nil, errMobileReviewDenied
	}
	for i, c := range name {
		if c == '/' {
			dir, err := r.root.Lstat(filepath.FromSlash(name[:i]))
			if err != nil {
				return nil, err
			}
			if !dir.IsDir() {
				return nil, errMobileReviewDenied
			}
		}
	}
	info, err := r.root.Lstat(filepath.FromSlash(name))
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() && !info.IsDir() {
		return nil, errMobileReviewDenied
	}
	return info, nil
}

type reviewFile struct {
	Path      string `json:"path"`
	Kind      string `json:"kind"`
	Text      string `json:"text"`
	Truncated bool   `json:"truncated"`
	Revision  string `json:"revision"`
	Next      int    `json:"nextOffset,omitempty"`
}

func (r *mobileReview) readFile(p mobileReviewRequest) (reviewFile, error) {
	result := reviewFile{Path: p.Path, Kind: "text"}
	info, err := r.entry(p.Path)
	if err != nil || !info.Mode().IsRegular() || info.Size() > reviewFileLimit {
		return result, errMobileReviewDenied
	}
	f, err := openMobileArtifactFile(r.root, filepath.FromSlash(p.Path))
	if err != nil {
		return result, errMobileReviewDenied
	}
	defer f.Close()
	current, err := f.Stat()
	if err != nil || !os.SameFile(info, current) {
		return result, errMobileReviewChanged
	}
	data, err := io.ReadAll(io.LimitReader(f, reviewFileLimit+1))
	if err != nil {
		return result, errMobileReviewDenied
	}
	after, err := r.entry(p.Path)
	if err != nil || !os.SameFile(info, after) || after.ModTime() != info.ModTime() || int64(len(data)) != info.Size() {
		return result, errMobileReviewChanged
	}
	result.Revision = fmt.Sprintf("%x", sha256.Sum256(data))
	if p.Offset > len(data) {
		return result, errMobileReviewChanged
	}
	if bytes.IndexByte(data, 0) >= 0 || !utf8.Valid(data) {
		result.Kind = "binary"
	} else {
		end := min(p.Offset+reviewPageBytes, len(data))
		if end < len(data) {
			for !utf8.RuneStart(data[end]) {
				end--
			}
			result.Truncated = true
			result.Next = end
		}
		if p.Offset < len(data) && !utf8.RuneStart(data[p.Offset]) {
			return result, errMobileDirectoryParams
		}
		result.Text = string(data[p.Offset:end])
	}
	return result, nil
}

type reviewFileEntry struct {
	Path string `json:"path"`
	Name string `json:"name"`
	Kind string `json:"kind"`
}

type reviewFileList struct {
	Entries   []reviewFileEntry `json:"entries"`
	Cursor    string            `json:"nextCursor,omitempty"`
	Truncated bool              `json:"truncated"`
	Revision  string            `json:"revision"`
}

func (r *mobileReview) listFiles(ctx context.Context, p mobileReviewRequest, search *mobileSearchResults) (reviewFileList, error) {
	result := reviewFileList{Entries: []reviewFileEntry{}}
	offset := 0
	if p.Cursor != "" {
		n, err := strconv.Atoi(p.Cursor)
		if err != nil || n <= 0 || n > reviewListLimit || strconv.Itoa(n) != p.Cursor {
			return result, errMobileDirectoryParams
		}
		offset = n
	}
	directory := "."
	if p.Directory != "" {
		info, err := r.entry(p.Directory)
		if err != nil || !info.IsDir() {
			return result, errMobileReviewDenied
		}
		directory = p.Directory
	}
	var names []string
	if search != nil {
		for _, candidate := range search.Candidates {
			if directory == "." || strings.HasPrefix(candidate.Path, directory+"/") {
				names = append(names, candidate.Path)
			}
		}
		result.Truncated = len(search.Candidates) >= reviewSearchLimit
	} else {
		f, err := r.root.Open(filepath.FromSlash(directory))
		if err != nil {
			return result, errMobileReviewDenied
		}
		defer f.Close()
		names, err = f.Readdirnames(reviewListLimit + 1)
		if err != nil && err != io.EOF {
			return result, errMobileReviewDenied
		}
		if len(names) > reviewListLimit {
			names = names[:reviewListLimit]
			result.Truncated = true
		}
		for i := range names {
			names[i] = path.Join(directory, names[i])
		}
		slices.Sort(names)
	}
	h := sha256.New()
	for _, name := range names {
		if ctx.Err() != nil {
			return result, errMobileReviewOffline
		}
		info, err := r.entry(name)
		if err != nil {
			continue
		}
		kind := "file"
		if info.IsDir() {
			kind = "directory"
		}
		fmt.Fprintf(h, "%s\x00%s\x00%d\x00%d\x00", name, kind, info.Size(), info.ModTime().UnixNano())
		result.Entries = append(result.Entries, reviewFileEntry{name, path.Base(name), kind})
	}
	result.Revision = fmt.Sprintf("%x", h.Sum(nil))
	if offset > len(result.Entries) {
		return result, errMobileReviewChanged
	}
	end := min(offset+reviewListPage, len(result.Entries))
	next := 0
	if end < len(result.Entries) {
		next = end
		result.Cursor = strconv.Itoa(next)
	}
	result.Entries = result.Entries[offset:end]
	return result, r.page("list:"+reviewDigest(directory, p.Query), p, result.Revision, offset, next)
}
