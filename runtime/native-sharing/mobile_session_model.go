package main

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
)

const (
	mobileModelSelectCapability = "session_set_model_v1"
	mobileEffortCapability      = "session_reasoning_effort_v1"
	mobileTierCapability        = "session_service_tier_v1"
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
	ReasoningEffort    string                   `json:"reasoningEffort,omitempty"`
	ServiceTier        string                   `json:"serviceTier,omitempty"`
	EffortControl      *mobilePreferenceControl `json:"effortControl,omitempty"`
	ServiceTierControl *mobilePreferenceControl `json:"serviceTierControl,omitempty"`
}

type mobilePreferenceControl struct {
	Through uint64   `json:"through"`
	Options []string `json:"options"`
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
			Snapshot          *struct {
				Capabilities struct {
					Reasoning bool `json:"reasoning"`
				} `json:"capabilities"`
				Reasoning   *mobileReasoning   `json:"reasoning"`
				ServiceTier *mobileServiceTier `json:"serviceTier"`
			} `json:"capabilitySnapshot"`
			Preferences struct {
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
	if snapshot := state.Configuration.Snapshot; snapshot != nil && state.Configuration.Model == model {
		if b.control(mobileEffortCapability) && snapshot.Capabilities.Reasoning {
			if choices := snapshot.Reasoning.project(); choices != nil {
				selection.EffortControl = &mobilePreferenceControl{*state.Through, choices.Options}
			}
		}
		if b.control(mobileTierCapability) && b.eligibility == nil {
			if choices := snapshot.ServiceTier.project(); choices != nil {
				selection.ServiceTierControl = &mobilePreferenceControl{*state.Through, choices.Options}
			}
		}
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
	_, err := b.updateModel(ctx, params.v4MobileTarget, params.mobileModelTarget, params)
	return mobileModelUpdateReply{OK: err == nil}, err
}

type mobilePreferenceTarget struct {
	v4MobileTarget
	mobileModelTarget
	ExpectedThrough *uint64 `json:"expectedThrough"`
}

func (b *mobileBusiness) setEffort(ctx context.Context, raw json.RawMessage) (*mobileModelSelection, error) {
	var params struct {
		mobilePreferenceTarget
		Effort string `json:"effort"`
	}
	if readMobileParams(raw, &params) != nil || !mobileReasoningKnown(params.Effort) {
		return nil, errMobileDirectoryParams
	}
	return b.setPreference(ctx, params.mobilePreferenceTarget, mobileCreatePreferences{ReasoningEffort: params.Effort})
}

func (b *mobileBusiness) setTier(ctx context.Context, raw json.RawMessage) (*mobileModelSelection, error) {
	var params struct {
		mobilePreferenceTarget
		ServiceTier      json.RawMessage `json:"serviceTier"`
		ClearServiceTier *bool           `json:"clearServiceTier"`
	}
	if readMobileParams(raw, &params) != nil {
		return nil, errMobileDirectoryParams
	}
	var tier string
	if params.ClearServiceTier != nil {
		if !*params.ClearServiceTier || len(params.ServiceTier) != 0 {
			return nil, errMobileDirectoryParams
		}
	} else if json.Unmarshal(params.ServiceTier, &tier) != nil || !mobileServiceTierKnown(tier) {
		return nil, errMobileDirectoryParams
	}
	if b.eligibility != nil {
		return nil, errMobileModelDenied
	}
	return b.setPreference(ctx, params.mobilePreferenceTarget, mobileCreatePreferences{ServiceTier: tier})
}

func (b *mobileBusiness) setPreference(ctx context.Context, params mobilePreferenceTarget, change mobileCreatePreferences) (*mobileModelSelection, error) {
	if params.ExpectedThrough == nil {
		return nil, errMobileDirectoryParams
	}
	if !b.hasControlTarget(params.v4MobileTarget) || b.inputAuthorize(ctx) != nil ||
		b.eligibility != nil && !b.eligibility.allowsModel(params.ProviderID, params.ModelID) {
		return nil, errMobileModelDenied
	}
	selected, err := b.adoptedModel(ctx, params.v4MobileTarget, nil)
	if err != nil || selected == nil || selected.mobileModelTarget != params.mobileModelTarget {
		return nil, errMobileModelChanged
	}
	control, choice := selected.EffortControl, change.ReasoningEffort
	if change.ReasoningEffort == "" {
		control, choice = selected.ServiceTierControl, change.ServiceTier
	}
	if control == nil || control.Through != *params.ExpectedThrough {
		return nil, errMobileModelChanged
	}
	if choice != "" && !slices.Contains(control.Options, choice) {
		return nil, errMobileModelRejected
	}
	request := struct {
		v4MobileTarget
		Expected struct {
			mobileModelTarget
			Through uint64 `json:"through"`
		} `json:"expectedModel"`
		Preferences any `json:"modelPreferences"`
	}{v4MobileTarget: params.v4MobileTarget, Preferences: change}
	request.Expected.mobileModelTarget = params.mobileModelTarget
	request.Expected.Through = *params.ExpectedThrough
	if choice == "" {
		type clear struct {
			Action string `json:"action"`
		}
		request.Preferences = struct {
			ServiceTier clear `json:"serviceTier"`
		}{clear{"clear"}}
	}
	if b.inputAuthorize(ctx) != nil {
		return nil, errMobileModelDenied
	}
	applied, err := b.updateModel(ctx, params.v4MobileTarget, params.mobileModelTarget, request)
	if err != nil {
		return nil, err
	}
	if b.inputAuthorize(ctx) != nil || !b.isCurrentTarget(params.v4MobileTarget) ||
		change.ReasoningEffort != "" && applied.ReasoningEffort != change.ReasoningEffort ||
		change.ReasoningEffort == "" && (applied.ReasoningEffort != selected.ReasoningEffort || applied.ServiceTierControl == nil ||
			change.ServiceTier != "" && applied.ServiceTier != change.ServiceTier) {
		return nil, errMobileModelUnknown
	}
	return applied, nil
}

func (b *mobileBusiness) updateModel(ctx context.Context, target v4MobileTarget, expected mobileModelTarget, params any) (*mobileModelSelection, error) {
	var update struct {
		Outcome string `json:"outcome"`
	}
	if err := b.callTarget(ctx, target, mobileNativeModelUpdate, params, &update); err != nil {
		if errors.Is(err, errMobileControlTarget) {
			return nil, errMobileModelDenied
		}
		var native *mobileBackendError
		if errors.As(err, &native) {
			switch native.Data.Kind {
			case "configuration_superseded":
				return nil, errMobileModelChanged
			case "invalid_params", "provider_failed":
				return nil, errMobileModelRejected
			}
		}
		return nil, errMobileModelUnknown
	}
	if update.Outcome != "adopted" && update.Outcome != "unchanged" {
		return nil, errMobileModelUnknown
	}
	model, err := b.adoptedModel(ctx, target, nil)
	if err != nil || model == nil {
		return nil, errMobileModelUnknown
	}
	if model.mobileModelTarget != expected {
		return nil, errMobileModelChanged
	}
	return model, nil
}
