package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/google/uuid"
)

func attachmentFrame(op, target, name, media string, index int, body, whole []byte, offset int, eof bool) string {
	digest := sha256.Sum256(whole)
	return fmt.Sprintf(`{"clientMessageId":%q,%s,"attachmentIndex":%d,"contentDigest":"sha256:%x","name":%q,"mediaType":%q,"size":%d,"offset":%d,"base64":%q,"eof":%t}`,
		op, target, index, digest, name, media, len(whole), offset, base64.StdEncoding.EncodeToString(body), eof)
}

func mobileAttachmentTestCall(t *testing.T, b *mobileBusiness, payload string) (mobileAttachmentUploadReply, *mobileError) {
	t.Helper()
	reply := b.respond(t.Context(), mobileRequest{Version: "2.0", ID: json.RawMessage("5"), Method: "attachment.upload", Params: json.RawMessage(payload)})
	if reply.Error != nil {
		return mobileAttachmentUploadReply{}, reply.Error
	}
	result, ok := reply.Result.(mobileAttachmentUploadReply)
	if !ok {
		t.Fatalf("unexpected upload response: %+v", reply)
	}
	return result, nil
}

func TestMobileAttachmentResumesOnOriginalTargetAndSettlesOneNativeImport(t *testing.T) {
	t.Run("ordinary", func(t *testing.T) {
		checkMobileAttachmentRecovery(t, nil)
	})
	t.Run("Store", func(t *testing.T) {
		checkMobileAttachmentRecovery(t, &accountIOSPolicy{Name: iosStorePolicy, Issuer: "https://issuer.test", Subject: "owner"})
	})
}

func checkMobileAttachmentRecovery(t *testing.T, policy *accountIOSPolicy) {
	t.Helper()
	dir := t.TempDir()
	ticket := accountTicket{AccountID: "owner", ComputerID: "host", ClientDeviceID: "phone", AuthorizedClientID: "grant", Generation: "g1", ClientPolicy: policy}
	data := []byte{0, 10, 255, 128, 9}
	var imports, sends, attempts atomic.Int32
	var lookupUnavailable atomic.Bool
	nativeID := newMobileInputStore(dir, ticket).nativeID(uuid.MustParse(fixtureInputID)).String()
	expectReceipt := fmt.Sprintf(`{"status":"accepted","event":{"id":"written","type":"input","name":"message","data":{"submission_id":%q}}}`, nativeID)
	authorizedReceipt := strings.Replace(expectReceipt, `"status":"accepted"`, `"status":"accepted","executionAuthorized":true`, 1)
	var authorized atomic.Bool
	dispatch := "session.submit"
	if policy != nil {
		dispatch = mobileIOSSubmitMethod
	}
	handle := func(request mobileInputTestRequest) string {
		if request.Method == "session.input_lookup" {
			var lookup v4MobileInputLookup
			if err := json.Unmarshal(request.Params, &lookup); err != nil || lookup.UUID != nativeID ||
				lookup.SessionID != "s" || lookup.BranchID != "real-branch" {
				t.Errorf("lookup lost the submitted attachment identity: %+v, %v", lookup, err)
				return ""
			}
			if lookupUnavailable.Load() {
				return `{"code":-32000,"data":{"appError":"service_reloading"}}`
			}
			if sends.Load() == 0 {
				return `{"status":"unknown"}`
			}
			if authorized.Load() {
				return authorizedReceipt
			}
			return expectReceipt
		}
		var input v4MobileStoreSubmit
		if request.Method != dispatch || json.Unmarshal(request.Params, &input) != nil ||
			input.SessionID != "s" || input.BranchID != "real-branch" || input.UUID != nativeID ||
			input.Text != "" || input.User == nil || len(input.User.Content) != 1 ||
			input.User.Content[0].Source == nil || input.User.Content[0].Source.FileID != "native-image" {
			t.Errorf("unexpected native input: %s %s", request.Method, request.Params)
			return ""
		}
		if policy != nil && (input.Identity.Owner != "credential/1" || input.Identity.Issuer != policy.Issuer || input.Identity.Subject != policy.Subject) {
			t.Errorf("Store attachment lost its execution authority: %+v", input.Identity)
			return ""
		}
		if attempts.Add(1) == 1 {
			return ""
		}
		sends.Add(1)
		return expectReceipt
	}
	configure := func(ticket accountTicket) *mobileBusiness {
		b := inputTestBusiness(t, newMobileInputStore(dir, ticket), handle)
		b.attachments = &mobileAttachmentStore{dir}
		if policy != nil {
			b.eligibility = &accountIOSEligibility{Owner: "credential/1", ClientPolicy: *policy}
		}
		b.fileImport = func(_ context.Context, header mobileNativeUploadHeader, input io.Reader, _ func(context.Context) error) (mobileNativeFile, bool, error) {
			got, err := io.ReadAll(input)
			if err != nil || !bytes.Equal(got, data) || header != (mobileNativeUploadHeader{"s", "image.png", int64(len(data)), true}) {
				t.Errorf("native uploader received %v, %+v, %v", got, header, err)
			}
			imports.Add(1)
			return mobileNativeFile{"/native/image.png", &mobileNativeImage{"file", "native-image", "image/png"}}, true, nil
		}
		return b
	}
	start := attachmentFrame(fixtureInputID, `"sessionId":"s"`, "image.png", "image/png", 0, data[:2], data, 0, false)
	end := attachmentFrame(fixtureInputID, `"sessionId":"s"`, "image.png", "image/png", 0, data[2:], data, 2, true)
	first := configure(ticket)
	startResult, startError := mobileAttachmentTestCall(t, first, start)
	if startError != nil || startResult.Offset != 2 || startResult.Complete || imports.Load() != 0 {
		t.Fatalf("first block: %+v %+v", startResult, startError)
	}
	next := configure(ticket)
	final, finalError := mobileAttachmentTestCall(t, next, end)
	if finalError != nil || final.ID != startResult.ID || final.Offset != int64(len(data)) || !final.Complete {
		t.Fatalf("final block: %+v %+v", final, finalError)
	}
	legacy, err := next.attachments.read(final.ID)
	if err != nil {
		t.Fatal(err)
	}
	legacy.Final = nil
	if err := next.attachments.save(legacy); err != nil {
		t.Fatal(err)
	}
	next.attachments.reclaimIdle(t.Context(), time.Now().Add(mobileAttachmentIdle+time.Minute))
	if _, err := os.Stat(next.attachments.path(final.ID, ".bin")); err != nil {
		t.Fatalf("discarded a prior receipt's bytes before establishing a terminal proof: %v", err)
	}
	reconnected := configure(ticket)
	for _, request := range []string{end, start} {
		if got, failure := mobileAttachmentTestCall(t, reconnected, request); failure != nil || got != final {
			t.Fatalf("final receipt did not survive reconnection: %+v %+v", got, failure)
		}
	}
	changed := strings.Replace(end, base64.StdEncoding.EncodeToString(data[2:]), "AAAI", 1)
	if _, failure := mobileAttachmentTestCall(t, reconnected, changed); failure == nil || failure.Code != -32602 {
		t.Fatalf("accepted altered replay: %+v", failure)
	}
	oversize := strings.Replace(start, `"size":5`, `"size":16777217`, 1)
	if _, failure := mobileAttachmentTestCall(t, reconnected, oversize); failure == nil || failure.Code != -32602 {
		t.Fatalf("accepted oversized attachment: %+v", failure)
	}
	ref, _ := json.Marshal(mobileInputAttachment{final.ID, "image.png", "image/png", uint64(len(data))})
	params := fmt.Sprintf(`{"target":{"sessionId":"s","branchId":"real-branch"},"clientMessageId":%q,"message":"","attachments":[%s]}`, fixtureInputID, ref)
	replaced := configure(ticket)
	replaced.active.BranchID = "replacement"
	if got := inputTestCall(t, replaced, "session.send_input", strings.Replace(params, "real-branch", "replacement", 1)); got.State != "notWritten" {
		t.Fatalf("cross-branch reference accepted: %+v", got)
	}
	other := ticket
	other.Generation = "g2"
	if got := inputTestCall(t, configure(other), "session.send_input", params); got.State != "notWritten" || sends.Load() != 0 {
		t.Fatalf("cross-grant reference accepted: %+v", got)
	}
	assertMobileSpoolReclaimed(t, *reconnected.attachments, final.ID)
	if got, failure := mobileAttachmentTestCall(t, reconnected, end); failure != nil || got != final {
		t.Fatalf("verified terminal chunk lost its receipt after reclamation: %+v %+v", got, failure)
	}
	if _, failure := mobileAttachmentTestCall(t, reconnected, changed); failure == nil || failure.Code != -32602 {
		t.Fatalf("accepted altered terminal replay after reclamation: %+v", failure)
	}
	if _, failure := mobileAttachmentTestCall(t, reconnected, start); failure == nil || failure.Data == nil ||
		failure.Data.Kind != "attachment_staging_expired" || failure.Data.NextOffset == nil || *failure.Data.NextOffset != 2 {
		t.Fatalf("acknowledged an earlier chunk without its bytes: %+v", failure)
	}
	if got := inputTestCall(t, reconnected, "session.send_input", params); got.State != "unknown" || attempts.Load() != 1 {
		t.Fatalf("lost submission settled unexpectedly: %+v", got)
	}
	status := fmt.Sprintf(`{"clientMessageId":%q}`, fixtureInputID)
	reconnected = configure(ticket)
	if got := inputTestCall(t, reconnected, "session.send_status", status); got.State != "unknown" || attempts.Load() != 1 {
		t.Fatalf("status dispatched a missing input: %+v", got)
	}
	lookupUnavailable.Store(true)
	if got := inputTestCall(t, reconnected, "session.send_input", params); got.State != "unknown" || attempts.Load() != 1 {
		t.Fatalf("unavailable lookup was treated as proof of absence: %+v", got)
	}
	lookupUnavailable.Store(false)
	if got := inputTestCall(t, replaced, "session.send_input", params); got.State != "unknown" || attempts.Load() != 1 {
		t.Fatalf("retried on another branch: %+v", got)
	}
	if policy != nil {
		if got := inputTestCall(t, reconnected, "session.send_input", params); got.State != "unknown" {
			t.Fatalf("Store attachment was acknowledged before authorization: %+v", got)
		}
		authorized.Store(true)
		reconnected = configure(ticket)
	}
	for range 2 {
		if got := inputTestCall(t, reconnected, "session.send_input", params); got.State != "accepted" || got.Event != "written" {
			t.Fatalf("attached input receipt: %+v", got)
		}
	}
	if got := inputTestCall(t, configure(ticket), "session.send_status", status); got.Event != "written" || got.State != "accepted" {
		t.Fatalf("original receipt missing after recovery: %+v", got)
	}
	if imports.Load() != 1 || sends.Load() != 1 || attempts.Load() != 2 {
		t.Fatalf("imported %d times, submitted %d times", imports.Load(), sends.Load())
	}
}

func assertMobileSpoolReclaimed(t *testing.T, store mobileAttachmentStore, id string) {
	t.Helper()
	store.reclaimIdle(t.Context(), time.Now().Add(mobileAttachmentIdle+time.Minute))
	if _, err := os.Stat(store.path(id, ".bin")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("staging bytes were not reclaimed: %v", err)
	}
}

func TestMobileAttachmentExpiredStagingRestartsWithoutCreatingASession(t *testing.T) {
	dir := t.TempDir()
	workspace := filepath.Join(dir, "project")
	hash, _ := mobileWorkspaceIdentity(workspace)
	input := newMobileInputStore(dir, accountTicket{AccountID: "owner", Generation: "g1"})
	b := inputTestBusiness(t, input, func(request mobileInputTestRequest) string {
		t.Errorf("expired staging caused native operation %s", request.Method)
		return ""
	})
	b.attachments = &mobileAttachmentStore{dir}
	b.directory.workspace = map[string]string{hash: workspace}
	target := fmt.Sprintf(`"createSession":{"clientMessageId":%q,"workspaceRootHash":%q}`, fixtureInputID, hash)
	data := []byte("prefix and tail")
	start := attachmentFrame(fixtureInputID, target, "notes.txt", "text/plain", 0, data[:6], data, 0, false)
	end := attachmentFrame(fixtureInputID, target, "notes.txt", "text/plain", 0, data[6:], data, 6, true)
	first, failure := mobileAttachmentTestCall(t, b, start)
	if failure != nil || first.Offset != 6 {
		t.Fatalf("initial staging: %+v %+v", first, failure)
	}
	complete, failure := mobileAttachmentTestCall(t, b, end)
	if failure != nil || !complete.Complete || complete.ID != first.ID {
		t.Fatalf("completed staging: %+v %+v", complete, failure)
	}
	native, err := input.operationID(fixtureInputID, false)
	if err != nil {
		t.Fatal(err)
	}
	unlock, err := b.attachments.lock(t.Context(), native.String())
	if err != nil {
		t.Fatal(err)
	}
	b.attachments.reclaimIdle(t.Context(), time.Now().Add(mobileAttachmentIdle+time.Minute))
	_, busyErr := os.Stat(b.attachments.path(first.ID, ".bin"))
	unlock()
	if busyErr != nil {
		t.Fatalf("reclaimed bytes held by the original input operation: %v", busyErr)
	}
	assertMobileSpoolReclaimed(t, *b.attachments, first.ID)
	ref, _ := json.Marshal(mobileInputAttachment{first.ID, "notes.txt", "text/plain", uint64(len(data))})
	send := fmt.Sprintf(`{"target":{"workspaceId":%q},"clientMessageId":%q,"message":"keep this draft","attachments":[%s]}`, hash, fixtureInputID, ref)
	if got := inputTestCall(t, b, "session.send_input", send); got.State != "notWritten" || got.Reason != "attachment_staging_expired" {
		t.Fatalf("expired staging did not reject before creation: %+v", got)
	}
	if _, failure := mobileAttachmentTestCall(t, b, end); failure == nil || failure.Data == nil ||
		failure.Data.Kind != "attachment_staging_expired" || failure.Data.NextOffset == nil || *failure.Data.NextOffset != 0 {
		t.Fatalf("expired offset was accepted: %+v", failure)
	}
	if got, failure := mobileAttachmentTestCall(t, b, start); failure != nil || got != first {
		t.Fatalf("original slot could not restart: %+v %+v", got, failure)
	}
	if got, failure := mobileAttachmentTestCall(t, b, end); failure != nil || got != complete {
		t.Fatalf("restarted slot did not complete: %+v %+v", got, failure)
	}
}

func TestMobileAttachmentCreationStagesBeforeCreatingAndWaitsForImport(t *testing.T) {
	for _, interruption := range []string{"none", "session.create", "session.attach", "import", "session.submit"} {
		t.Run(interruption, func(t *testing.T) { testMobileAttachmentCreatedInput(t, interruption) })
	}
}

func testMobileAttachmentCreatedInput(t *testing.T, interruption string) {
	lostReceipt := interruption == "import"
	var interrupted atomic.Bool
	var firstLaunch atomic.Value
	dir := t.TempDir()
	workspace := filepath.Join(dir, "project")
	child := filepath.Join(dir, "managed", "feature")
	hash, _ := mobileWorkspaceIdentity(workspace)
	store := newMobileInputStore(dir, accountTicket{AccountID: "owner", Generation: "g1"})
	var created, submitted, imported atomic.Int32
	handle := func(request mobileInputTestRequest) string {
		switch request.Method {
		case "session.workspace.summaries":
			return fmt.Sprintf(`{"workspaces":[{"cwd":%q,"nonAcpSessionCount":1}]}`, workspace)
		case "session.create":
			var launch v4MobileCreate
			if json.Unmarshal(request.Params, &launch) != nil || launch.LaunchID == "" ||
				launch.Model == nil || launch.Model.Model != "model" || launch.Preferences == nil ||
				launch.Preferences.ReasoningEffort != "high" || launch.Preferences.ServiceTier != "priority" ||
				launch.Worktree == nil || launch.Worktree.Base != "main" {
				t.Errorf("missing original launch choices: %s", request.Params)
				return ""
			}
			if previous := firstLaunch.Load(); previous == nil {
				firstLaunch.Store(string(request.Params))
				created.Add(1)
			} else if previous != string(request.Params) || interruption != "session.create" {
				t.Errorf("unexpected replay or changed launch: %s", request.Params)
				return ""
			}
			if interruption == request.Method && interrupted.CompareAndSwap(false, true) {
				return ""
			}
			return `{"sessionId":"new"}`
		case "worktree.list":
			return fmt.Sprintf(`{"worktrees":[{"root":%q,"sourceCwd":%q,"branch":"feature","sessions":["new"],"missing":false,"gitMissing":false,"unknown":false,"unregistered":false}]}`, child, workspace)
		case "session.catalog":
			return fmt.Sprintf(`{"sessions":[{"sessionId":"new","cwd":%q,"sourceCwd":%q,"createdAt":1720000000000,"updatedAt":1720000000000,"closed":false,"running":false,"pendingApprovalCount":0,"pendingQuestionCount":0}]}`, child, workspace)
		case "session.detach":
			return "{}"
		case "session.attach":
			var attach v4MobileAttach
			if json.Unmarshal(request.Params, &attach) != nil || attach.Cwd != child || attach.SessionID != "new" {
				t.Errorf("created session did not attach its managed worktree: %s", request.Params)
				return ""
			}
			if interruption == request.Method && interrupted.CompareAndSwap(false, true) {
				return ""
			}
			return fmt.Sprintf(`{"sessionId":"new","cwd":%q,"defaultBranch":{"branchId":"main","sequence":0}}`, child)
		case "session.history.mobile":
			return `{"items":[],"through":0,"nextAfter":0,"done":true,"historySource":"live_owner","execution":"idle"}`
		case "session.input_lookup":
			if interruption != "session.submit" || submitted.Load() != 0 {
				t.Errorf("unexpected lookup: %s", request.Params)
			}
			return `{"status":"unknown"}`
		case "session.submit":
			if interruption == request.Method && interrupted.CompareAndSwap(false, true) {
				return ""
			}
			submitted.Add(1)
			var input v4MobileSubmit
			if lostReceipt || imported.Load() != 1 || json.Unmarshal(request.Params, &input) != nil ||
				input.SessionID != "new" || input.BranchID != "main" || input.Text != "" ||
				input.User == nil || len(input.User.Content) != 2 ||
				input.User.Content[0] != (v4MobileContentBlock{Type: "text", Text: "keep this draft"}) ||
				input.User.Content[1] != (v4MobileContentBlock{Type: "text", Text: "[file.txt](</native/file.txt>)"}) {
				t.Errorf("submitted before a valid attachment import: %s", request.Params)
				return ""
			}
			return fmt.Sprintf(`{"event":{"id":"accepted","type":"input","name":"message","data":{"submission_id":%q}}}`, input.UUID)
		default:
			t.Errorf("unexpected native request %s", request.Method)
		}
		return ""
	}
	configure := func() *mobileBusiness {
		b := inputTestBusiness(t, store, handle)
		b.controls = []string{mobileInputResumeCapability, mobileCreatePreferencesCapability, mobileCreateWorktreeCapability, mobileWorktreeGroupCapability}
		b.directory.groupWorktrees = true
		b.active = nil
		b.attachments = &mobileAttachmentStore{dir}
		b.fileImport = func(_ context.Context, header mobileNativeUploadHeader, _ io.Reader, _ func(context.Context) error) (mobileNativeFile, bool, error) {
			imported.Add(1)
			if created.Load() != 1 || header.SessionID != "new" || header.Image {
				t.Errorf("attachment imported before confirming its created session: %+v", header)
			}
			if lostReceipt {
				return mobileNativeFile{}, true, io.EOF
			}
			return mobileNativeFile{Path: "/native/file.txt"}, true, nil
		}
		return b
	}
	first := configure()
	first.directory.workspace = map[string]string{hash: workspace}
	data := []byte("file body")
	upload := attachmentFrame(fixtureInputID, fmt.Sprintf(`"createSession":{"clientMessageId":%q,"workspaceRootHash":%q}`, fixtureInputID, hash),
		"file.txt", "text/plain", 0, data, data, 0, true)
	staged, failure := mobileAttachmentTestCall(t, first, upload)
	if failure != nil || !staged.Complete || created.Load() != 0 || imported.Load() != 0 {
		t.Fatalf("staging caused a native effect: %+v %+v", staged, failure)
	}
	if repeated, failure := mobileAttachmentTestCall(t, configure(), upload); failure != nil || repeated != staged {
		t.Fatalf("lost first-and-final chunk receipt: %+v %+v", repeated, failure)
	}
	unrelated := strings.Replace(upload, hash, strings.Repeat("0", 64), 1)
	if _, failure := mobileAttachmentTestCall(t, configure(), unrelated); failure == nil || failure.Code != -32602 || created.Load() != 0 {
		t.Fatalf("an unknown workspace was admitted: %+v", failure)
	}
	ref, _ := json.Marshal(mobileInputAttachment{staged.ID, "file.txt", "text/plain", uint64(len(data))})
	params := fmt.Sprintf(`{"target":{"workspaceId":%q,"model":{"providerId":"route","modelId":"model"},"modelPreferences":{"reasoningEffort":"high","serviceTier":"priority"},"worktree":{"base":"main"}},"clientMessageId":%q,"message":"keep this draft","attachments":[%s]}`, hash, fixtureInputID, ref)
	if interruption != "none" && !lostReceipt {
		pending := mobileInputReply{State: "unknown", ID: fixtureInputID}
		switch interruption {
		case "session.attach":
			pending.State, pending.Session, pending.Input = "created", "new", "notSubmitted"
		case "session.submit":
			pending.State, pending.Session, pending.Branch, pending.Input = "created", "new", "main", "unknown"
		}
		if got := inputTestCall(t, first, "session.send_input", params); got != pending {
			t.Fatalf("lost initial receipt: %+v", got)
		}
		status := fmt.Sprintf(`{"clientMessageId":%q}`, fixtureInputID)
		for range 3 {
			if got := inputTestCall(t, configure(), "session.send_status", status); got != pending || submitted.Load() != 0 {
				t.Fatalf("status mutated the initial outcome: %+v", got)
			}
		}
		changed := strings.Replace(params, `"priority"`, `"flex"`, 1)
		if got := inputTestCall(t, configure(), "session.send_input", changed); got.State != "conflict" {
			t.Fatalf("changed creation options reused an upload: %+v", got)
		}
		if interruption == "session.create" {
			legacy := configure()
			legacy.controls = []string{mobileCreatePreferencesCapability, mobileCreateWorktreeCapability, mobileWorktreeGroupCapability}
			if got := inputTestCall(t, legacy, "session.send_input", params); got != pending || imported.Load() != 0 {
				t.Fatalf("lost launch retried without negotiation: %+v", got)
			}
		}
	}
	want := mobileInputReply{State: "created", ID: fixtureInputID, Session: "new", Branch: "main", Input: "notSubmitted"}
	wantSubmits := int32(0)
	if !lostReceipt {
		want.State, want.Input, want.Event = "accepted", "", "accepted"
		wantSubmits = 1
	}
	for _, business := range []*mobileBusiness{configure(), first} {
		if got := inputTestCall(t, business, "session.send_input", params); got != want {
			t.Fatalf("lost the original session or claimed the input was sent: %+v", got)
		}
	}
	assertMobileSpoolReclaimed(t, *first.attachments, staged.ID)
	latest, failure := mobileAttachmentTestCall(t, configure(), upload)
	if lostReceipt {
		if failure == nil || failure.Data == nil || failure.Data.Kind != "attachment_import_unknown" {
			t.Fatalf("unconfirmed import returned a finished transfer: %+v", failure)
		}
	} else if failure != nil || latest != staged {
		t.Fatalf("confirmed upload could not be replayed: %+v %+v", latest, failure)
	}
	if created.Load() != 1 || imported.Load() != 1 || submitted.Load() != wantSubmits {
		t.Fatalf("created=%d imported=%d submitted=%d", created.Load(), imported.Load(), submitted.Load())
	}
}

func TestMobileNativeFileUsesTheOriginalInstanceAndWaitsForReceipt(t *testing.T) {
	backend := mobileBackend{instanceID: "owner"}
	payload := []byte{0, 10, 128, 255}
	dial := func(context.Context) (io.ReadWriteCloser, error) {
		conn, peer := net.Pipe()
		go func() {
			defer peer.Close()
			read := bufio.NewReader(peer)
			hello, err := read.ReadBytes('\n')
			if err != nil || !bytes.Contains(hello, []byte(`"method":"hello"`)) {
				t.Errorf("native connection opened without hello: %s %v", hello, err)
				return
			}
			fmt.Fprintln(peer, `{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":4,"instanceId":"owner","features":["native.uploadSessionFile"]}}`)
			header, err := read.ReadBytes('\n')
			if err != nil || !bytes.Contains(header, []byte(`"byteLength":4`)) {
				t.Errorf("incorrect upload header: %s %v", header, err)
				return
			}
			fmt.Fprintln(peer, `{"jsonrpc":"2.0","method":"native.uploadSessionFile.ready"}`)
			body := make([]byte, len(payload))
			if _, err := io.ReadFull(read, body); err != nil || !bytes.Equal(body, payload) {
				t.Errorf("invalid raw upload body: %v %v", body, err)
				return
			}
			fmt.Fprintln(peer, `{"jsonrpc":"2.0","id":2,"result":{"path":"/session/attachment.bin"}}`)
		}()
		return conn, nil
	}
	receipt, dispatched, err := backend.importFile(dial)(t.Context(), mobileNativeUploadHeader{"s", "attachment.bin", int64(len(payload)), false}, bytes.NewReader(payload),
		func(context.Context) error { return nil })
	if err != nil || !dispatched || receipt.Path != "/session/attachment.bin" {
		t.Fatalf("native upload receipt: %+v %t %v", receipt, dispatched, err)
	}
}
