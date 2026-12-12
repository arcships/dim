package main

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"strconv"
)

const (
	mobileContextUsageCapability = "context_usage_v1"
	mobileNativeContextUsage     = "session.context.usage"
)

var errMobileUsageRead = errors.New("Conversation context usage could not be read.")

type mobileUsageSnapshot struct {
	mobileModelTarget
	UsedTokens          uint64 `json:"usedTokens"`
	ContextWindowTokens uint64 `json:"contextWindowTokens"`
	Estimated           bool   `json:"estimated"`
}

type mobileUsageReply struct {
	SessionID string               `json:"sessionId"`
	Snapshot  *mobileUsageSnapshot `json:"snapshot,omitempty"`
}

func (b *mobileBusiness) contextUsage(ctx context.Context, raw json.RawMessage) (any, error) {
	var params struct {
		SessionID string `json:"sessionId"`
	}
	if readMobileParams(raw, &params) != nil || params.SessionID == "" {
		return nil, errMobileDirectoryParams
	}
	if b.active == nil || b.active.SessionID != params.SessionID || b.active.BranchID == "" {
		return nil, errMobileControlTarget
	}
	if b.inputAuthorize(ctx) != nil {
		return nil, errMobileControlDenied
	}
	target := b.active.v4MobileTarget
	reply := mobileUsageReply{SessionID: params.SessionID}
	var usage struct {
		Through *uint64         `json:"through"`
		Used    json.RawMessage `json:"estimatedInputTokens"`
		Window  json.RawMessage `json:"contextWindow"`
	}
	if err := b.call(ctx, mobileNativeContextUsage, target, &usage); err != nil {
		var native *mobileBackendError
		if errors.As(err, &native) {
			switch native.Data.Kind {
			case "context_usage_unavailable", "context_not_configured", "context_model_failed":
				return reply, nil
			}
			if native.Code == -32601 {
				return reply, nil
			}
		}
		return nil, errMobileUsageRead
	}
	used, knownUsed := mobileUsageTokens(usage.Used)
	window, knownWindow := mobileUsageTokens(usage.Window)
	if usage.Through == nil || !knownUsed || !knownWindow || window == 0 {
		return reply, nil
	}
	model, err := b.adoptedModel(ctx, target, usage.Through)
	if err != nil {
		return nil, errMobileUsageRead
	}
	if model == nil || b.eligibility != nil && !b.eligibility.allowsModel(model.ProviderID, model.ModelID) {
		return reply, nil
	}
	reply.Snapshot = &mobileUsageSnapshot{model.mobileModelTarget, used, window, true}
	return reply, nil
}

func mobileUsageTokens(number json.RawMessage) (uint64, bool) {
	if len(number) == 0 || len(number) > 48 || (number[0] != '-' && (number[0] < '0' || number[0] > '9')) {
		return 0, false
	}
	estimate, err := strconv.ParseFloat(string(number), 64)
	tokens := math.Round(estimate)
	if err != nil || estimate < 0 || tokens > 9007199254740991 {
		return 0, false
	}
	return uint64(tokens), true
}
