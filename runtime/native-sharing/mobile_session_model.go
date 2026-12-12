package main

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
)

const (
	mobileModelSelectCapability = "session_set_model_v1"
	mobileNativeModelGet        = "session.model.get"
	mobileNativeModelUpdate     = "session.model.update"
)

var (
	errMobileModelDenied   = errors.New("The conversation model is no longer available to this connection.")
	errMobileModelChanged  = errors.New("The selected model changed. Refresh the conversation before choosing again.")
	errMobileModelRejected = errors.New("The model selection was rejected. Check the available models.")
	errMobileModelUnknown  = errors.New("The model selection could not be confirmed. Refresh the conversation before choosing again.")
)

type mobileModelSelection struct {
	mobileModelTarget
	ReasoningEffort string `json:"reasoningEffort,omitempty"`
	ServiceTier     string `json:"serviceTier,omitempty"`
}

func (b *mobileBusiness) adoptedModel(ctx context.Context, target v4MobileTarget, through *uint64) (*mobileModelSelection, error) {
	params := struct {
		v4MobileTarget
		Through *uint64 `json:"through,omitempty"`
	}{target, through}
	var state struct {
		BranchID      string  `json:"branchId"`
		Through       *uint64 `json:"through"`
		Configuration *struct {
			Model             mobileModelTarget `json:"model"`
			CatalogProviderID string            `json:"catalogProviderId"`
			Preferences       struct {
				ReasoningEffort string `json:"reasoningEffort"`
				ServiceTier     string `json:"serviceTier"`
			} `json:"modelPreferences"`
		} `json:"configuration"`
	}
	if err := b.call(ctx, mobileNativeModelGet, params, &state); err != nil {
		return nil, err
	}
	if state.BranchID != target.BranchID || state.Through == nil || state.Configuration == nil ||
		through != nil && *state.Through != *through {
		return nil, nil
	}
	model := state.Configuration.Model
	if state.Configuration.CatalogProviderID != "" {
		model.ProviderID = state.Configuration.CatalogProviderID
	}
	if model.ProviderID == "" || model.ModelID == "" {
		return nil, errMobileModelUnknown
	}
	selection := mobileModelSelection{mobileModelTarget: model}
	if effort := state.Configuration.Preferences.ReasoningEffort; mobileReasoningKnown(effort) {
		selection.ReasoningEffort = effort
	}
	if tier := state.Configuration.Preferences.ServiceTier; mobileServiceTierKnown(tier) {
		selection.ServiceTier = tier
	}
	return &selection, nil
}

func mobileReasoningKnown(effort string) bool {
	switch effort {
	case "none", "minimal", "low", "medium", "high", "xhigh", "max", "on":
		return true
	default:
		return false
	}
}

type mobileModelUpdateReply struct {
	OK bool `json:"ok"`
}

func (b *mobileBusiness) setModel(ctx context.Context, raw json.RawMessage) (mobileModelUpdateReply, error) {
	var params struct {
		v4MobileTarget
		mobileModelTarget
	}
	if readMobileParams(raw, &params) != nil || strings.TrimSpace(params.ProviderID) == "" || strings.TrimSpace(params.ModelID) == "" {
		return mobileModelUpdateReply{}, errMobileDirectoryParams
	}
	if !b.hasControlTarget(params.v4MobileTarget) || b.inputAuthorize(ctx) != nil {
		return mobileModelUpdateReply{}, errMobileModelDenied
	}
	if b.eligibility != nil && !b.eligibility.allowsModel(params.ProviderID, params.ModelID) {
		return mobileModelUpdateReply{}, errMobileModelRejected
	}
	var update struct {
		Outcome string `json:"outcome"`
	}
	if err := b.call(ctx, mobileNativeModelUpdate, params, &update); err != nil {
		var native *mobileBackendError
		if errors.As(err, &native) {
			switch native.Data.Kind {
			case "configuration_superseded":
				return mobileModelUpdateReply{}, errMobileModelChanged
			case "invalid_params", "provider_failed":
				return mobileModelUpdateReply{}, errMobileModelRejected
			}
		}
		return mobileModelUpdateReply{}, errMobileModelUnknown
	}
	if update.Outcome != "adopted" && update.Outcome != "unchanged" {
		return mobileModelUpdateReply{}, errMobileModelUnknown
	}
	model, err := b.adoptedModel(ctx, params.v4MobileTarget, nil)
	if err != nil || model == nil {
		return mobileModelUpdateReply{}, errMobileModelUnknown
	}
	if model.mobileModelTarget != params.mobileModelTarget {
		return mobileModelUpdateReply{}, errMobileModelChanged
	}
	return mobileModelUpdateReply{OK: true}, nil
}
