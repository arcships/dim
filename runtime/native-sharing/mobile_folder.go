package main

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

const (
	mobileFolderListCapability   = "workspace_directory_list_v1"
	mobileFolderCreateCapability = "workspace_create_v1"
)

type mobileFolderEntry struct {
	Name string `json:"name"`
	Path string `json:"path"`
}

type mobileFolderPage struct {
	Root       string              `json:"root"`
	Entries    []mobileFolderEntry `json:"entries"`
	HasMore    bool                `json:"hasMore"`
	NextCursor string              `json:"nextCursor,omitempty"`
}

type mobileFolderSelection struct {
	Workspace mobileWorkspaceItem `json:"workspace"`
}

func (b *mobileBusiness) canSelectFolder() bool {
	return b.localEndpoint != "" && b.input != nil && !b.readOnly && b.eligibility == nil &&
		b.control(mobileFolderListCapability) && b.control(mobileFolderCreateCapability) && b.control(mobileInputResumeCapability)
}

func nativeMobileFolderPath(path string) string {
	if runtime.GOOS == "windows" {
		return "\\\\?\\" + path
	}
	return path
}

func visibleMobileFolderEntry(path string) bool {
	name := strings.ToLower(filepath.Base(path))
	if strings.HasPrefix(name, ".") {
		return false
	}
	switch name {
	case "keychains", "credentials", "secrets", "appdata", "library", "windows", "programdata", "system volume information":
		return false
	}
	switch strings.ToLower(path) {
	case "/dev", "/etc", "/proc", "/sys", "/run", "/root", "/var", "/system", "/private":
		return false
	}
	info, err := os.Lstat(path)
	return err == nil && info.IsDir() && !hiddenMobileFolder(info)
}

func (b *mobileBusiness) folderID(path string) (string, error) {
	if !filepath.IsAbs(path) || len(path) > 32768 || filepath.Clean(path) != path || len(filepath.VolumeName(path)) > 2 {
		return "", errMobileDirectoryParams
	}
	ancestor := filepath.VolumeName(path) + string(filepath.Separator)
	for part := range strings.SplitSeq(strings.TrimPrefix(path, ancestor), string(filepath.Separator)) {
		ancestor = filepath.Join(ancestor, part)
		if !visibleMobileFolderEntry(ancestor) {
			return "", errMobileControlDenied
		}
	}
	dir, err := mobileFolderIdentity(path)
	if err != nil {
		return "", errMobileControlDenied
	}
	wire, _ := json.Marshal([]string{"folder-v1", b.input.scope, b.localEndpoint, path, dir})
	return fmt.Sprintf("%x", sha256.Sum256(wire)), nil
}

func (b *mobileBusiness) inspectFolder(ctx context.Context, path string) (string, []mobileFolderEntry, error) {
	if err := b.inputAuthorize(ctx); err != nil {
		return "", nil, errMobileControlDenied
	}
	id, err := b.folderID(path)
	if err != nil {
		return "", nil, err
	}
	var page struct {
		Path        string              `json:"path"`
		Directories []mobileFolderEntry `json:"directories"`
	}
	if err := b.call(ctx, "workspace.files.directories", struct {
		Path string `json:"path"`
	}{path}, &page); err != nil {
		return "", nil, err
	}
	if current, err := b.folderID(path); err != nil || id != current || page.Path != nativeMobileFolderPath(path) || page.Directories == nil || b.inputAuthorize(ctx) != nil {
		return "", nil, errMobileControlDenied
	}
	return id, page.Directories, nil
}

func (b *mobileBusiness) listFolders(ctx context.Context, raw json.RawMessage) (mobileFolderPage, error) {
	var p struct {
		Path   string `json:"path"`
		Limit  *int   `json:"limit"`
		Cursor string `json:"cursor"`
	}
	var out mobileFolderPage
	if readMobileParams(raw, &p) != nil {
		return out, errMobileDirectoryParams
	}
	window, err := mobileListWindow(p.Limit, p.Cursor)
	if err != nil {
		return out, err
	}
	if p.Path == "" {
		p.Path, err = os.UserHomeDir()
		if err != nil {
			return out, errMobileControlDenied
		}
	}
	id, entries, err := b.inspectFolder(ctx, p.Path)
	if err != nil {
		return out, err
	}
	scope := mobileCatalogScope{rootHash: "folder:" + id, limit: window.Limit}
	cursor, err := b.directory.cursor(window.Cursor, scope)
	if err != nil {
		return out, err
	}
	out.Root, out.Entries = p.Path, []mobileFolderEntry{}
	for _, entry := range entries {
		child := filepath.Join(p.Path, entry.Name)
		if entry.Name <= cursor.native || !filepath.IsLocal(entry.Name) || filepath.Base(entry.Name) != entry.Name ||
			nativeMobileFolderPath(child) != entry.Path || !visibleMobileFolderEntry(child) {
			continue
		}
		if len(out.Entries) == window.Limit {
			out.HasMore = true
			out.NextCursor = b.directory.mobileCursor(mobileCatalogCursor{scope: scope, native: out.Entries[len(out.Entries)-1].Name})
			break
		}
		out.Entries = append(out.Entries, mobileFolderEntry{Name: entry.Name, Path: child})
	}
	return out, nil
}

func (s mobileInputStore) folderPath(id string) string {
	return filepath.Join(s.dir, "rcp-folder-v1-"+s.scope+"-"+id+".json")
}

func (b *mobileBusiness) selectFolder(ctx context.Context, raw json.RawMessage) (mobileFolderSelection, error) {
	var p struct {
		Root                         string `json:"workspaceRoot"`
		IncludeDirectoryAvailability bool   `json:"includeDirectoryAvailability"`
		IncludeWorkspaceRootPath     bool   `json:"includeWorkspaceRootPath"`
	}
	if readMobileParams(raw, &p) != nil || p.Root == "" {
		return mobileFolderSelection{}, errMobileDirectoryParams
	}
	id, _, err := b.inspectFolder(ctx, p.Root)
	if err != nil {
		return mobileFolderSelection{}, err
	}
	if err := writeJSON(b.input.folderPath(id), p.Root, replaceDurably); err != nil {
		return mobileFolderSelection{}, errMobileControlDenied
	}
	item := mobileWorkspaceEntry(nativeMobileFolderPath(p.Root), false)
	if p.IncludeWorkspaceRootPath {
		item.RootPath = p.Root
	}
	item.ID, item.DirectoryAvailable = id, p.IncludeDirectoryAvailability
	return mobileFolderSelection{Workspace: item}, nil
}

func (b *mobileBusiness) selectedFolder(ctx context.Context, id string) (string, error) {
	if !b.canSelectFolder() || !validMobileWorkspaceHash(id) {
		return "", nil
	}
	var path string
	err := load(b.input.folderPath(id), &path)
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	if err != nil || b.inputAuthorize(ctx) != nil {
		return "", errMobileControlDenied
	}
	if current, err := b.folderID(path); err != nil || current != id {
		return "", errMobileWorkspaceRefresh
	}
	return path, nil
}
