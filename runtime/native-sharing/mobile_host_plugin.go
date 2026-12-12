package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sync"
	"sync/atomic"
	"time"

	"github.com/google/uuid"
)

type mobileRuntimeMessage struct {
	OK      bool                   `json:"ok"`
	Type    string                 `json:"type"`
	ID      uint64                 `json:"id"`
	Result  json.RawMessage        `json:"result"`
	Request mobileAdmissionRequest `json:"request"`
}

type mobileHostProcess struct {
	stop    context.CancelFunc
	done    chan struct{}
	writer  *json.Encoder
	writeMu sync.Mutex
	nextID  atomic.Uint64
	mu      sync.Mutex
	pending map[uint64]chan mobileRuntimeMessage
	grants  map[string]func(context.Context, bool) (mobileAdmissionReply, error)
}

func launchMobileHost(ctx context.Context, dir, runtimeDir, endpoint string) (*mobileHostProcess, error) {
	path, err := os.MkdirTemp(runtimeDir, ".mobile-")
	if err != nil {
		return nil, err
	}
	defer func() {
		if path != "" {
			_ = os.RemoveAll(path)
		}
	}()
	config := filepath.Join(path, "rutis.json")
	rows := []linkRow{{
		ID: "mobile-remote", Name: "go:dim-mobile-remote", Isolate: map[string]string{},
		Config: mobilePluginConfig{Directory: dir, Endpoint: endpoint},
	}}
	binaries := map[string]goBinaries{"go": {[]string{sibling("dim-mobile-remote")}}}
	if err := save(config, manifest[linkRow]{"dim-mobile", binaries, rows}); err != nil {
		return nil, err
	}
	run, stop := context.WithCancel(ctx)
	cmd := exec.CommandContext(run, sibling("dim-terminal-transport"), "mobile-remote", config)
	cmd.Dir = path
	cmd.Stderr = os.Stderr
	input, err := cmd.StdinPipe()
	if err != nil {
		stop()
		return nil, err
	}
	output, err := cmd.StdoutPipe()
	if err != nil {
		stop()
		_ = input.Close()
		return nil, err
	}
	cmd.Cancel = input.Close
	cmd.WaitDelay = 3 * time.Second
	if err := cmd.Start(); err != nil {
		stop()
		_ = input.Close()
		_ = output.Close()
		return nil, err
	}
	host := &mobileHostProcess{
		stop: stop, done: make(chan struct{}), writer: json.NewEncoder(input),
		pending: make(map[uint64]chan mobileRuntimeMessage),
		grants:  make(map[string]func(context.Context, bool) (mobileAdmissionReply, error)),
	}
	dirOwned := path
	path = ""
	ready := make(chan struct{})
	go func() {
		defer close(host.done)
		defer os.RemoveAll(dirOwned)
		defer stop()
		defer input.Close()
		defer cmd.Wait()
		host.read(run, output, ready)
		_ = input.Close()
	}()
	startup, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	select {
	case <-ready:
		return host, nil
	case <-host.done:
		return nil, errors.New("mobile plugin failed to load")
	case <-startup.Done():
		stop()
		return nil, startup.Err()
	}
}

func (h *mobileHostProcess) send(message any) error {
	h.writeMu.Lock()
	defer h.writeMu.Unlock()
	return h.writer.Encode(message)
}

func (h *mobileHostProcess) read(ctx context.Context, output io.Reader, ready chan struct{}) {
	scanner := bufio.NewScanner(output)
	scanner.Buffer(make([]byte, 4096), 2*mobileFrameLimit)
	checks := make(chan struct{}, 16)
	for scanner.Scan() {
		var frame mobileRuntimeMessage
		if json.Unmarshal(scanner.Bytes(), &frame) != nil {
			return
		}
		switch frame.Type {
		case "ready":
			if ready == nil {
				return
			}
			close(ready)
			ready = nil
		case "reply":
			h.mu.Lock()
			waiter := h.pending[frame.ID]
			delete(h.pending, frame.ID)
			h.mu.Unlock()
			if waiter != nil {
				waiter <- frame
			}
		case "check":
			select {
			case checks <- struct{}{}:
				go func() {
					defer func() { <-checks }()
					h.replyAdmission(ctx, frame)
				}()
			default:
				h.replyAdmission(ctx, mobileRuntimeMessage{ID: frame.ID})
			}
		default:
			return
		}
	}
}

func (h *mobileHostProcess) replyAdmission(ctx context.Context, frame mobileRuntimeMessage) {
	h.mu.Lock()
	check := h.grants[frame.Request.AdmissionID]
	h.mu.Unlock()
	var result *mobileAdmissionReply
	if check != nil {
		wait, cancel := context.WithTimeout(ctx, accountCheckTimeout)
		admitted, err := check(wait, frame.Request.Write)
		cancel()
		if err == nil {
			result = &admitted
		}
	}
	_ = h.send(struct {
		Type   string                `json:"type"`
		ID     uint64                `json:"id"`
		Result *mobileAdmissionReply `json:"result"`
	}{"admitted", frame.ID, result})
}

func (h *mobileHostProcess) call(ctx context.Context, method string, input, output any) error {
	id := h.nextID.Add(1)
	waiter := make(chan mobileRuntimeMessage, 1)
	h.mu.Lock()
	if len(h.pending) >= 48 {
		h.mu.Unlock()
		return errors.New("mobile plugin is busy")
	}
	h.pending[id] = waiter
	h.mu.Unlock()
	defer func() {
		h.mu.Lock()
		delete(h.pending, id)
		h.mu.Unlock()
	}()
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := h.send(struct {
		Type    string `json:"type"`
		ID      uint64 `json:"id"`
		Method  string `json:"method"`
		Request any    `json:"request"`
	}{"call", id, method, input}); err != nil {
		return err
	}
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-h.done:
		return errMobilePluginClosed
	case result := <-waiter:
		if !result.OK {
			return errors.New("mobile plugin operation failed")
		}
		if output != nil {
			return json.Unmarshal(result.Result, output)
		}
		return nil
	}
}

func (h *mobileHostProcess) open(ctx, lifetime context.Context, request mobilePluginOpen, check func(context.Context, bool) (mobileAdmissionReply, error)) (*mobileRelayBusiness, error) {
	request.AdmissionID = uuid.NewString()
	h.mu.Lock()
	h.grants[request.AdmissionID] = check
	h.mu.Unlock()
	remove := func() {
		h.mu.Lock()
		delete(h.grants, request.AdmissionID)
		h.mu.Unlock()
	}
	var opened mobilePluginOpened
	if err := h.call(ctx, "open", request, &opened); err != nil {
		remove()
		return nil, err
	}
	if opened.ID == "" || !opened.Ping.OK {
		remove()
		return nil, errMobilePluginClosed
	}
	stop := context.AfterFunc(lifetime, remove)
	return &mobileRelayBusiness{
		ping: opened.Ping,
		receive: func(ctx context.Context, frame json.RawMessage) error {
			return h.call(ctx, "receive", mobilePluginFrame{opened.mobilePluginConnectionID, frame}, nil)
		},
		next: func(ctx context.Context) (mobilePluginNext, error) {
			var result mobilePluginNext
			err := h.call(ctx, "next", opened.mobilePluginConnectionID, &result)
			return result, err
		},
		close: func() {
			stop()
			remove()
			ctx, cancel := context.WithTimeout(context.Background(), accountCheckTimeout)
			defer cancel()
			_ = h.call(ctx, "close", opened.mobilePluginConnectionID, nil)
		},
	}, nil
}

func superviseMobileHost(ctx context.Context, dir, runtimeDir, endpoint string, available *atomic.Pointer[mobileHostProcess]) {
	ticker := time.NewTicker(accountPoll)
	defer ticker.Stop()
	var worker *mobileHostProcess
	defer func() {
		if worker != nil {
			available.Store(nil)
			worker.stop()
			<-worker.done
		}
	}()
	for ctx.Err() == nil {
		var saved sharingHost
		_, artifact := os.Stat(sibling("dim-mobile-remote"))
		enabled := artifact == nil && load(filepath.Join(dir, "rcp-host.json"), &saved) == nil &&
			saved.Enabled && saved.MobileEnabled
		if !enabled && worker != nil {
			available.Store(nil)
			worker.stop()
			<-worker.done
			worker = nil
		}
		if enabled && worker == nil {
			worker, _ = launchMobileHost(ctx, dir, runtimeDir, endpoint)
			available.Store(worker)
		}
		var done <-chan struct{}
		if worker != nil {
			done = worker.done
		}
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		case <-done:
			available.Store(nil)
			worker = nil
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}
		}
	}
}
