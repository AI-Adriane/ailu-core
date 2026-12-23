"""Ailu Python SDK.

A thin, Pythonic wrapper over the Ailu Rust engine, exposed through a native
pyo3 extension module. This SDK and the TypeScript SDK share ONE Rust engine —
the same graph validator and DSL compiler back both languages, so behaviour is
identical across the ecosystem (the multi-language-SDK strategy: one engine,
thin per-language SDKs).

The native extension (`ailu.ailu`, built from `crates/py-bindings`)
speaks JSON in / JSON out. This module hides that boundary, taking and returning
native Python `dict`/`list` values.

:class:`GraphRunner` runs a graph on the engine with your code as steps (host
nodes), tools, conditions, event handlers and a cancellation check — the same
runner the TypeScript SDK drives. A replay never calls your steps or tools: the
engine serves what the recorded run returned.

:func:`run_catalog_graph`, :func:`resume_catalog_graph` and
:func:`replay_catalog_graph` run a saved graph whose nodes carry their agent,
component and fan-out settings: the engine reads those settings itself, as it
does for the TypeScript ``runCatalogGraph``. :func:`create_graph` builds such a
graph step by step, as the TypeScript ``createGraph`` does.
"""

from __future__ import annotations

import inspect
import json
import os
import uuid
import warnings as _warnings
from dataclasses import dataclass
from typing import Any, Callable, Dict, List, Mapping, Optional, Protocol, Union

# The native extension is a submodule whose leaf import name ("ailu") matches
# the `PyInit_ailu` symbol emitted by the `#[pymodule] fn ailu` in Rust.
from . import ailu as _native  # type: ignore[attr-defined]

__all__ = [
    "validate_graph",
    "compile_graph_yaml",
    "engine_version",
    "available_providers",
    "resolve_model",
    "list_components",
    "list_prebuilt",
    "run_component",
    "run_prebuilt",
    "llm_complete",
    "prebuilt",
    "GraphRunner",
    "InvalidFanOutLimitsError",
    "HostNodeInput",
    "run_catalog_graph",
    "resume_catalog_graph",
    "replay_catalog_graph",
    "verify_replay_decisions",
    "replayed_decisions",
    "call_key_of",
    "call_input_of",
    "explain_run",
    "create_graph",
    "GraphBuilder",
    "CompiledGraph",
    "Tool",
    "create_embeddings",
    "Embeddings",
    "create_vector_store",
    "VectorStore",
    "cosine_similarity",
    "sleep_until",
    "wait_for_signal",
    "recovery_needs_review",
    "RecoveryNeedsReview",
    "read_suspend_meta",
    "read_signal",
    "ApprovalEngine",
    "Checkpointer",
    "InMemoryApprovalEngine",
    "GraphValidationError",
    "GraphCompileError",
    "RunError",
    "ApiKeyEnvNotAllowedError",
    "API_KEY_ENV_ALLOWLIST_ENV",
    "HostNodeBindingError",
    "ApprovalNotGrantedError",
    "ApprovalRefusedError",
    "ApprovalSelfApprovalError",
]


class GraphValidationError(ValueError):
    """Raised when a graph definition cannot even be parsed as JSON.

    Note: a *structurally invalid* graph does NOT raise — :func:`validate_graph`
    returns the list of validation errors instead. This is raised only when the
    input cannot be serialised/parsed at the JSON boundary.
    """


class GraphCompileError(ValueError):
    """Raised when DSL YAML fails to parse, compile, or validate."""


class RunError(ValueError):
    """Raised when a component, prebuilt-agent or graph run fails.

    Covers an unknown component kind / agent name, invalid params or input, an
    engine spec the engine refuses, a replay that diverged from its recording,
    and a handler/runtime failure reported by the Rust engine.
    """


class InvalidFanOutLimitsError(RunError):
    """A host fan-out option is malformed or exceeds its engine ceiling."""

    code = "AILU_INVALID_FAN_OUT_LIMITS"


def _validate_fan_out_limits(value):
    """Snapshot host options; Rust independently enforces the same hard ceilings."""
    if value is None:
        return None
    bounds = {"maxItems": (128, 1024), "maxConcurrency": (8, 32), "maxTotalItems": (512, 4096)}
    if not isinstance(value, Mapping) or any(key not in bounds for key in value):
        raise InvalidFanOutLimitsError("fan_out_limits must contain only maxItems, maxConcurrency, maxTotalItems")
    result = {}
    for key, (default, ceiling) in bounds.items():
        setting = value.get(key, default)
        if type(setting) is not int or not 1 <= setting <= ceiling:
            raise InvalidFanOutLimitsError(f"fan-out limit {key!r} must be an integer in 1..{ceiling}")
        result[key] = setting
    return result


#: The operator variable that restricts which variables ``api_key_env`` may name:
#: comma-separated exact names and prefixes ending in ``*`` (``AILU_ENDPOINT_*``).
#: Unset or empty, no name is allowed. A name that matches no entry is refused
#: before it is read. The engine and the TypeScript SDK read the same one.
API_KEY_ENV_ALLOWLIST_ENV = "AILU_API_KEY_ENV_ALLOWLIST"


class ApiKeyEnvNotAllowedError(RunError):
    """Raised when ``api_key_env`` names a variable that
    ``AILU_API_KEY_ENV_ALLOWLIST`` does not allow. Names the variable, never a value.

    Attributes:
        env_var: The refused variable name.
    """

    def __init__(self, env_var: str) -> None:
        super().__init__(
            f"api_key_env names {env_var!r}, which {API_KEY_ENV_ALLOWLIST_ENV} does not "
            "allow: this host only reads keys from the variables its operator listed there"
        )
        self.env_var = env_var


def _api_key_env_allowed(allowlist: str, name: str) -> bool:
    """Whether ``name`` matches an entry of the allow-list value ``allowlist``.

    Entries are trimmed and blank ones ignored; an entry ending in ``*`` is a
    prefix (only a trailing ``*`` is a wildcard), any other is an exact,
    case-sensitive name. An empty list allows no name.
    """
    for entry in (part.strip() for part in allowlist.split(",")):
        if not entry:
            continue
        if entry.endswith("*"):
            if name.startswith(entry[:-1]):
                return True
        elif name == entry:
            return True
    return False


class _MissingEndpointKeyError(RunError):
    """The variable ``api_key_env`` names is unset or empty (``env_var``: its name)."""

    def __init__(self, env_var: str, base_url: str) -> None:
        super().__init__(f"no key for {base_url}: set {env_var} in the environment")
        self.env_var = env_var


def _resolve_api_key_env(
    name: Optional[str], env: Mapping[str, str], base_url: str
) -> Optional[str]:
    """The key in the variable ``name`` for ``base_url``, under the operator's allow-list.

    The name is trimmed, as the engine does; a blank or absent name is a keyless
    endpoint (``None``). A name the allow-list refuses raises
    :class:`ApiKeyEnvNotAllowedError` before anything is read.
    """
    var = (name or "").strip()
    if not var:
        return None
    allowlist = env.get(API_KEY_ENV_ALLOWLIST_ENV)
    if not _api_key_env_allowed(allowlist or "", var):
        raise ApiKeyEnvNotAllowedError(var)
    key = env.get(var)
    if not key:
        raise _MissingEndpointKeyError(var, base_url)
    return key


class HostNodeBindingError(RunError):
    """Raised by the catalog runner when a ``nodes`` binding cannot run.

    Its id names no node of the graph or its subgraphs, or names an agent, a
    component, a human gate or a subgraph node — those run on the engine.

    Attributes:
        node_id: The binding's node id.
        reason: Why the node cannot be bound.
    """

    def __init__(self, node_id: str, reason: str) -> None:
        super().__init__(f"host node {node_id!r} can't be bound: {reason}")
        self.node_id = node_id
        self.reason = reason


def engine_version() -> str:
    """Return the version string of the bound Rust engine."""
    return _native.engine_version()


def validate_graph(definition: Dict[str, Any]) -> List[Dict[str, Any]]:
    """Validate a graph definition.

    Args:
        definition: A graph definition as a plain ``dict`` (the same shape as
            ``GraphDefinition`` JSON).

    Returns:
        A list of validation-error dicts, each with ``code`` (e.g.
        ``"INVALID_EDGE_REFERENCE"``), ``message``, and ``path``. An empty list
        means the graph is structurally sound.

    Raises:
        GraphValidationError: If the definition cannot be encoded/parsed as JSON.
    """
    try:
        payload = json.dumps(definition)
    except (TypeError, ValueError) as error:
        raise GraphValidationError(f"definition is not JSON-serialisable: {error}") from error
    try:
        result = _native.validate_graph_json(payload)
    except ValueError as error:
        raise GraphValidationError(str(error)) from error
    return json.loads(result)


def compile_graph_yaml(yaml: str) -> Dict[str, Any]:
    """Compile Ailu DSL graph YAML into a validated graph definition.

    Args:
        yaml: The graph DSL document as a string.

    Returns:
        The compiled ``GraphDefinition`` as a ``dict``.

    Raises:
        GraphCompileError: On parse, DSL, or structural validation failure.
    """
    try:
        result = _native.compile_graph_yaml(yaml)
    except ValueError as error:
        raise GraphCompileError(str(error)) from error
    return json.loads(result)


# ---------------------------------------------------------------------------
# Model policy
# ---------------------------------------------------------------------------


def available_providers() -> List[str]:
    """Return the LLM providers usable in the current process environment.

    The set is derived from env credentials by the Rust engine
    (``ModelPolicy::available_from_env``): e.g. ``MISTRAL_API_KEY`` enables
    ``"mistral"``, ``ANTHROPIC_API_KEY`` enables ``"anthropic"``, and
    ``AILU_USE_OLLAMA=1`` enables ``"ollama"``.

    Returns:
        A list of provider id strings (empty when no credentials are present).
    """
    return json.loads(_native.available_providers())


def resolve_model(
    tier: str,
    available: Optional[List[str]] = None,
    *,
    provider: Optional[str] = None,
    model: Optional[str] = None,
) -> Dict[str, Any]:
    """Resolve a capability tier to a concrete model choice.

    Args:
        tier: A capability tier — one of ``"frontier"``, ``"balanced"``,
            ``"fast"``, or ``"creative"``.
        available: The providers to choose among. When ``None``, the providers
            are derived from the process environment (see
            :func:`available_providers`).
        provider: Optional provider override. When set, it wins over the policy
            choice and the result is flagged ``recommended = False``.
        model: Optional model override (same override semantics as ``provider``).

    Returns:
        A ``ModelChoice`` dict: ``{"provider": str, "model": str,
        "recommended": bool}``.

    Raises:
        ValueError: On an unknown tier, an unknown provider, or a malformed
            override at the JSON boundary.
    """
    available_json = None if available is None else json.dumps(available)
    override = {}
    if provider is not None:
        override["provider"] = provider
    if model is not None:
        override["model"] = model
    override_json = json.dumps(override) if override else None
    result = _native.resolve_model(tier, available_json, override_json)
    return json.loads(result)


# ---------------------------------------------------------------------------
# Catalogs
# ---------------------------------------------------------------------------


def list_components() -> List[str]:
    """Return the component kinds the engine knows how to build.

    Returns:
        A list of component-kind strings (e.g. ``"promptBuilder"``).
    """
    return json.loads(_native.list_components())


def list_prebuilt() -> List[Dict[str, Any]]:
    """Return every prebuilt micro-agent definition.

    Returns:
        A list of ``PrebuiltAgent`` dicts (camelCase keys: ``name``,
        ``description``, ``tier``, ``systemPrompt``, ``toolNames``,
        ``suspendForApproval``, ``outputChannel``).
    """
    return json.loads(_native.list_prebuilt())


# ---------------------------------------------------------------------------
# Run paths (fully on Rust)
# ---------------------------------------------------------------------------


def run_component(kind: str, params: Dict[str, Any], channels: Dict[str, Any]) -> Dict[str, Any]:
    """Run a single component handler, fully on Rust.

    Args:
        kind: The component kind to build (see :func:`list_components`).
        params: The component's configuration (e.g.
            ``{"template": "Hi {{name}}!", "into": "prompt"}``).
        channels: The initial channel snapshot the handler reads from.

    Returns:
        The component's channel-update map (its output patch) as a dict.

    Raises:
        RunError: On an unknown kind, invalid params/channels, or a handler
            failure reported by the engine.
    """
    try:
        params_json = json.dumps(params)
        channels_json = json.dumps(channels)
    except (TypeError, ValueError) as error:
        raise RunError(f"params/channels are not JSON-serialisable: {error}") from error
    try:
        result = _native.run_component(kind, params_json, channels_json)
    except ValueError as error:
        raise RunError(str(error)) from error
    return json.loads(result)


def run_prebuilt(
    name: str,
    input: Any,
    *,
    provider: Optional[str] = None,
    model: Optional[str] = None,
) -> Dict[str, Any]:
    """Run a prebuilt micro-agent, fully on Rust.

    The agent's model is resolved from its tier and the env-available providers
    (honouring the optional ``provider``/``model`` override); the gateway falls
    back to a deterministic mock when no provider credentials are present, so a
    run still completes offline.

    Args:
        name: The prebuilt agent name (see :func:`list_prebuilt`).
        input: The agent input (any JSON-serialisable value), seeded into the
            run's ``input`` channel.
        provider: Optional provider override for model resolution.
        model: Optional model override for model resolution.

    Returns:
        A ``RunOutcome`` dict: ``{"status": str, "channels": dict,
        "resolvedModel": {"provider": str, "model": str}}``.

    Raises:
        RunError: On an unknown agent name, invalid input, or a runtime error.
    """
    try:
        input_json = json.dumps(input)
    except (TypeError, ValueError) as error:
        raise RunError(f"input is not JSON-serialisable: {error}") from error
    options = {}
    if provider is not None:
        options["provider"] = provider
    if model is not None:
        options["model"] = model
    options_json = json.dumps(options) if options else None
    try:
        result = _native.run_prebuilt(name, input_json, options_json)
    except ValueError as error:
        raise RunError(str(error)) from error
    return json.loads(result)


def llm_complete(
    input: Union[str, List[Mapping[str, str]]],
    *,
    provider: Optional[str] = None,
    model: Optional[str] = None,
    tier: Optional[str] = None,
    max_tokens: Optional[int] = None,
    temperature: Optional[float] = None,
    response_format: Optional[Mapping[str, Any]] = None,
    provider_keys: Optional[Mapping[str, str]] = None,
    base_url: Optional[str] = None,
    api_key_env: Optional[str] = None,
) -> Dict[str, Any]:
    """Call a model once, through the engine's gateway (the TypeScript ``model.invoke()``).

    Args:
        input: The user's message, or the conversation as
            ``[{"role": "system" | "user" | "assistant", "content": str}]``.
        provider: ``"anthropic"``, ``"openai"``, ``"mistral"``, ``"google"``, …
            Its key comes from ``provider_keys``, else the environment
            (``ANTHROPIC_API_KEY``, …); with ``AILU_LLM_MOCK=1`` and no key, the
            engine's offline mock answers.
        model: The provider's model id. Defaults to the provider's.
        tier: Without ``provider``, ``"fast"``, ``"balanced"``, ``"frontier"`` or
            ``"creative"``: the engine picks a provider and model among the keys
            set (:func:`resolve_model`). One of ``provider`` and ``tier`` is
            required.
        max_tokens: Upper bound on the reply's tokens. Defaults to 16,000 in the Rust
            gateway, capped at a known lower model output limit.
        temperature: Sampling temperature.
        response_format: ``{"schema": <JSON Schema>, "name"?: str}`` to constrain
            the reply to JSON (provider-native structured output).
        provider_keys: ``{"anthropic": "<key>", ...}``, used before the
            environment's.
        base_url: A custom OpenAI-compatible endpoint (vLLM, LM Studio, a
            gateway, …). Its key is read only from ``api_key_env`` (none: the
            endpoint is keyless), never from a provider's variable.
        api_key_env: The environment variable holding ``base_url``'s key. It must
            match an entry in ``AILU_API_KEY_ENV_ALLOWLIST``; unset or empty lists
            allow no named variable.

    Returns:
        The response: ``content``, ``toolCalls``, ``stopReason``, ``usage``,
        ``model``, ``provider``.

    Raises:
        ValueError: When neither ``provider`` nor ``tier`` is given.
        RunError: An unknown provider, a missing key, or the provider's error.
        ApiKeyEnvNotAllowedError: ``api_key_env`` names a variable that
            ``AILU_API_KEY_ENV_ALLOWLIST`` does not allow (a :class:`RunError`).
    """
    keys: Dict[str, str] = dict(provider_keys or {})
    if base_url:
        provider = provider or "openai"
        key = _resolve_api_key_env(api_key_env, os.environ, base_url)
        keys = {} if key is None else {provider: key}
    elif provider is None:
        if tier is None:
            raise ValueError("llm_complete needs a provider or a tier")
        choice = resolve_model(tier)
        provider = choice["provider"]
        model = model or choice["model"]
    messages = [{"role": "user", "content": input}] if isinstance(input, str) else list(input)
    request: Dict[str, Any] = {"provider": provider, "model": model or "", "messages": messages}
    if base_url:
        request["baseUrl"] = base_url
    if max_tokens is not None:
        request["maxTokens"] = max_tokens
    if temperature is not None:
        request["temperature"] = temperature
    if response_format is not None:
        request["responseFormat"] = {
            "type": "jsonSchema",
            "name": response_format.get("name", "output"),
            "schema": response_format["schema"],
            "strict": True,
        }
    try:
        request_json = json.dumps(request)
    except (TypeError, ValueError) as error:
        raise RunError(f"the request is not JSON-serialisable: {error}") from error
    try:
        result = _native.llm_complete(request_json, json.dumps(keys))
    except ValueError as error:
        raise RunError(str(error)) from error
    return json.loads(result)


class _PrebuiltAccessor:
    """Ergonomic accessor for the prebuilt micro-agents.

    Each attribute resolves to a callable bound to that agent name, so::

        ailu.prebuilt.summarizer("some long text")

    is shorthand for ``ailu.run_prebuilt("summarizer", "some long text")``.
    Any attribute name is accepted; an unknown agent surfaces as a
    :class:`RunError` only when the returned callable is invoked.
    """

    def __getattr__(self, name: str):
        if name.startswith("_"):
            raise AttributeError(name)

        def _run(input: Any, *, provider: Optional[str] = None, model: Optional[str] = None):
            return run_prebuilt(name, input, provider=provider, model=model)

        _run.__name__ = name
        _run.__qualname__ = f"prebuilt.{name}"
        _run.__doc__ = f"Run the '{name}' prebuilt agent (see run_prebuilt)."
        return _run

    def __dir__(self):
        return [agent["name"] for agent in list_prebuilt()]


prebuilt = _PrebuiltAccessor()
"""Ergonomic accessor: ``ailu.prebuilt.<agent_name>(input, ...)``."""


# ---------------------------------------------------------------------------
# Durable timers and external signals (ADR 0009)
# ---------------------------------------------------------------------------

SLEEP_UNTIL_KEY = "__sleepUntil"
"""Reserved key of a step's update: suspend the run as a durable timer."""
WAIT_FOR_SIGNAL_KEY = "__waitForSignal"
"""Reserved key of a step's update: suspend the run until a signal arrives."""
SUSPEND_META_KEY = "__suspend"
"""Channel holding why a run is suspended (``reason``, ``wakeAt``, ``awaitingSignal``)."""
SIGNALS_KEY = "__signals"
"""Channel holding the payloads of delivered signals, by name."""
RECOVERY_NEEDS_REVIEW = "recovery_needs_review"
"""The suspend reason of a run that :func:`recovery_needs_review` stopped (ADR 0063)."""


def sleep_until(wake_at: str, update: Optional[Mapping[str, Any]] = None) -> Dict[str, Any]:
    """Return this from a step to suspend the run until ``wake_at``.

    The step's ``update`` is applied first. ``wake_at`` is opaque to the engine
    (an ISO-8601 date, say): it never sleeps or reads a clock. Your scheduler
    reads it with :func:`read_suspend_meta` and resumes the run then; the run
    continues past the step.
    """
    return {**dict(update or {}), SLEEP_UNTIL_KEY: wake_at}


def wait_for_signal(
    name: str, *, wake_at: Optional[str] = None, update: Optional[Mapping[str, Any]] = None
) -> Dict[str, Any]:
    """Return this from a step to suspend the run until the signal ``name`` arrives.

    Deliver it with :meth:`GraphRunner.signal`; its payload lands in the
    ``__signals`` channel (read it with :func:`read_signal`). With ``wake_at``,
    the run also wakes then if the signal never comes. ``update`` is applied
    first.
    """
    out = {**dict(update or {}), WAIT_FOR_SIGNAL_KEY: name}
    if wake_at is not None:
        out[SLEEP_UNTIL_KEY] = wake_at
    return out


@dataclass(frozen=True)
class RecoveryNeedsReview:
    """What :func:`recovery_needs_review` builds.

    The runner recognises the instance, so no data that a step relays (a model's
    answer, a request body) can stop a run. It is not a mapping: inside an update
    or a tool result, it fails the step.
    """

    call_number: int


def recovery_needs_review(*, call_number: int) -> RecoveryNeedsReview:
    """Return this from a host node that does not know whether a call took effect (ADR 0063).

    The run stops, and the step is not done: no update applies, no edge is
    followed and no retry is spent. The run suspends with the reason
    ``"recovery_needs_review"``, and :func:`read_suspend_meta` gives the call to
    settle.

    The engine never resumes on its own. Once a person has settled the call,
    resume the run: the step runs again with the same channels and the same
    ``effect_key``, so it finds what it recorded under that key.
    ``call_number`` is a whole number, zero or more, that the step picks to tell
    its calls apart. A parallel branch cannot suspend a run: there, this fails
    the step.
    """
    return RecoveryNeedsReview(call_number)


def _channels(state: Any) -> Mapping[str, Any]:
    if isinstance(state, HostNodeInput):
        return state.channels
    channels = state.get("channels") if isinstance(state, Mapping) else None
    return channels if isinstance(channels, Mapping) else {}


def read_suspend_meta(state: Any) -> Optional[Dict[str, Any]]:
    """Why a run is suspended: ``{"reason", "wakeAt"?, "awaitingSignal"?, "calls"?}``.

    ``reason`` is ``"human-gate"``, ``"interrupt"``, ``"timer"``, ``"signal"``
    or ``"recovery_needs_review"``. For the last one, ``calls`` holds the calls to
    settle, each ``{"runId", "nodeId", "occurrence", "callNumber", "effectKey"}``:
    ``occurrence`` is the run's state version when the step was entered, so two
    passes of a loop differ. The state saved when a run is resumed, or
    cancelled before the step runs, still lists them: read its ``status`` to know
    whether the run is suspended. ``None`` when the state carries no suspension.
    ``state`` is a run state (or a :class:`HostNodeInput`).
    """
    raw = _channels(state).get(SUSPEND_META_KEY)
    if isinstance(raw, Mapping) and isinstance(raw.get("reason"), str):
        return dict(raw)
    return None


def read_signal(state: Any, name: str) -> Any:
    """The payload of the signal ``name`` delivered to a run, or ``None``.

    ``state`` is a run state or the :class:`HostNodeInput` of the step that
    reads it.
    """
    signals = _channels(state).get(SIGNALS_KEY)
    return signals.get(name) if isinstance(signals, Mapping) else None


# ---------------------------------------------------------------------------
# Reading a run (ADR 0045 D3.4)
# ---------------------------------------------------------------------------


def verify_replay_decisions(
    attested: List[Mapping[str, Any]], replayed: List[Mapping[str, Any]]
) -> Dict[str, Any]:
    """Check that a replay reproduced the decisions a run was attested for.

    Replay-as-evidence: a decision is ``{"status", "subject"}``, and ``"callKey"``
    when it names its call (ADR 0051 D3); the two lists are compared in order.
    When the attested decision names its call, the replayed one must name the
    same; when it names none (evidence attested before ADR 0051), the subjects
    are compared, as before. Other fields are carried, not compared. This is
    the faithfulness check, not the tamper-evidence of the signed chain.

    Returns:
        ``{"ok", "attested", "replayed", "mismatches"}``, where each mismatch is
        ``{"index", "attested"?, "replayed"?}``: a decision missing on one side,
        or whose status, subject or call differs.
    """
    try:
        attested_json = json.dumps([dict(decision) for decision in attested])
        replayed_json = json.dumps([dict(decision) for decision in replayed])
    except (TypeError, ValueError) as error:
        raise RunError(f"decisions are not JSON-serialisable: {error}") from error
    return json.loads(_native.engine_verify_replay_decisions(attested_json, replayed_json))


def replayed_decisions(
    outcome: Mapping[str, Any],
    definition: Mapping[str, Any],
    subgraphs: Optional[List[Mapping[str, Any]]] = None,
) -> List[Dict[str, Any]]:
    """The decisions a replay re-derives: the replayed side of :func:`verify_replay_decisions`.

    A replay files nothing, and its ``pendingApprovals`` never name the human gate
    it stopped at. The decisions it re-derives are the requests a run files where
    it stopped, read from the engine's filing plan (ADR 0045 D3.1), as the
    TypeScript ``replayedDecisions`` does: an agent's tool requests (each with its
    ``"callKey"``), then the human gate (``"gate:<node id>"``). ``"status"`` is
    blank: the signed chain proves the human's decision. Nothing for a replay that
    did not suspend.

    Raises :class:`RunError` when the engine refuses the wait the replay stopped at.

    Args:
        outcome: What :func:`replay_catalog_graph` returned.
        definition: The graph it replayed; ``subgraphs`` the subgraphs it was given.
    """
    if outcome.get("status") != "suspended":
        return []
    state = dict(outcome["state"])
    # A replay stashed no request id: ask what a run stopping here files.
    state["channels"] = {**dict(state.get("channels") or {}), "__approvalIds": []}
    plan = json.loads(
        _native.engine_catalog_approval_plan(
            json.dumps(
                {
                    "graph": dict(definition),
                    "subgraphs": [dict(subgraph) for subgraph in subgraphs or []],
                    "state": state,
                }
            )
        )
    )
    if plan.get("refusal") is not None:
        # The plan lists no request for a wait it refuses: reading that as "no decision" would
        # let a replay that was never checked read as reproducing an empty chain.
        raise RunError(f"the replay stopped at a wait the engine refuses: {plan['refusal']}")
    return [
        {
            "status": "",
            "subject": request["subject"]["description"],
            **(
                {"callKey": request["subject"]["callKey"]}
                if request["subject"].get("callKey") is not None
                else {}
            ),
        }
        for request in plan["requests"]
    ]


def call_key_of(name: str, input_json: str) -> str:
    """A call's identity (ADR 0051 D1): ``<name>#`` + hex(sha256(``call_input_of(input_json)``)).

    What the engine files as ``callKey`` for a gated call, signs and compares on replay. It takes
    the arguments' JSON **text**: a parsed Python value has already lost what tells ``40`` from
    ``40.0``. Given a filed ``callInput``, it returns the filed ``callKey``.

    Raises:
        ValueError: ``input_json`` is not JSON.
    """
    return _native.call_key_of(name, input_json)


def call_input_of(input_json: str) -> str:
    """The canonical text of a call's arguments, the exact bytes its call key hashes (ADR 0051 D1).

    Keys sorted by their UTF-8 bytes at every depth, compact, numbers as the engine parsed them,
    so a host checks a filed call with ``sha256(callInput)``.

    Raises:
        ValueError: ``input_json`` is not JSON.
    """
    return _native.call_input_of(input_json)


def explain_run(
    state: Mapping[str, Any], events: Optional[List[Mapping[str, Any]]] = None
) -> Dict[str, Any]:
    """Explain where a run stands, from its state and, optionally, its events.

    Args:
        state: A run's ``GraphState`` (``outcome["state"]``).
        events: Its lifecycle events, as ``on_event`` received them.

    Returns:
        ``{"runId", "status", "currentNode", "summary", "channels"}``, plus
        ``"suspended"`` (``reason``, ``node``, ``awaitingSignal``/``wakeAt``/``calls``,
        ``nextAction``) for a suspended run, ``"failure"`` for a failed one
        when the events say what failed, and ``"recentEvents"`` (the last 20,
        type and node) when events are given. Channel names only, never their
        values. ``summary`` and ``nextAction`` name the TypeScript calls
        (``app.resume(runId)``…); in Python they are ``resume_catalog_graph``
        and the :class:`GraphRunner` methods.
    """
    try:
        state_json = json.dumps(dict(state))
        events_json = None if events is None else json.dumps([dict(event) for event in events])
    except (TypeError, ValueError) as error:
        raise RunError(f"the state or the events are not JSON-serialisable: {error}") from error
    return json.loads(_native.engine_explain_run(state_json, events_json))


# ---------------------------------------------------------------------------
# Graph runner (ADR 0045 D2.2)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class HostNodeInput:
    """What a host node receives for one execution.

    Attributes:
        node_id: The node's id.
        channels: The run's channels when the node starts.
        effect_key: sha256 of (run id, node id, state version at the node's
            entry). A retry of the same step from the same checkpoint gets the
            same key; the next run, or the next pass in a loop, gets another.
            Perform an external effect (a message sent, a record written) at
            most once per key.
    """

    node_id: str
    channels: Dict[str, Any]
    effect_key: str


HostNode = Callable[[HostNodeInput], Optional[Mapping[str, Any]]]
"""A host node: receives a :class:`HostNodeInput`, returns the channel update."""

_InterruptibleHostNode = Callable[[HostNodeInput], Union[Mapping[str, Any], RecoveryNeedsReview, None]]


def _synchronous(value: Any, what: str) -> Any:
    """Refuse an awaitable: host functions are called synchronously."""
    if inspect.isawaitable(value):
        close = getattr(value, "close", None)
        if callable(close):
            close()  # no "never awaited" warning for a coroutine we refuse
        raise TypeError(f"{what} returned an awaitable; host functions must be synchronous")
    return value


class GraphRunner:
    """Run a graph on the Rust engine, with your code as steps and tools.

    The runner takes the static part of an ``EngineSpec`` — at least ``graph``,
    and any of ``subgraphs``, ``agents``, ``componentNodes``, ``mapAgents``,
    ``providerKeys``, ``fsPolicy``, ``skills`` (camelCase keys, as the engine
    reads them) — plus your functions:

    * ``nodes``: ``{node_id: fn(HostNodeInput) -> dict}``. A plain action node
      whose step is your code; its return value is the channel update, or
      :func:`recovery_needs_review` to stop the run on a call it is unsure of. The
      engine journals each execution when recording (``AILU_LLM_RECORD=1``) and
      a replay serves the journal instead of calling it again.
    * ``tools``: ``{name: fn(input) -> result}``. A tool an agent may call.
    * ``conditions``: ``{name: fn(channels) -> bool}``. The named conditions of
      the graph's conditional edges. A missing one fails the run rather than
      route it down a branch by default.
    * ``on_event``: ``fn(event_dict)``, called for every run lifecycle event.

    Each call returns the run outcome as a dict: ``state`` (the graph state,
    channels included), ``status`` (``"completed"``, ``"suspended"``,
    ``"failed"`` or ``"cancelled"``), ``pendingApprovals``, and when recording
    ``replayJournal`` (a JSON string) and ``entryState`` (on a start) — store
    those two to replay the run later.

    Functions are called synchronously, on the calling thread. An exception in a
    step or a tool fails it, and the run unless the graph handles the failure.

    Raises:
        RunError: When the engine refuses the spec, or a replay diverges from
            its recording.
    """

    def __init__(
        self,
        spec: Mapping[str, Any],
        *,
        fan_out_limits: Optional[Mapping[str, int]] = None,
        nodes: Optional[Mapping[str, _InterruptibleHostNode]] = None,
        tools: Optional[Mapping[str, Callable[[Any], Any]]] = None,
        conditions: Optional[Mapping[str, Callable[[Dict[str, Any]], bool]]] = None,
        on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
    ) -> None:
        if "graph" not in spec:
            raise ValueError("the engine spec needs a 'graph'")
        self._nodes: Dict[str, _InterruptibleHostNode] = dict(nodes or {})
        self._tools: Dict[str, Callable[[Any], Any]] = dict(tools or {})
        self._conditions = dict(conditions or {})
        self._on_event = on_event
        base = dict(spec)
        limits = _validate_fan_out_limits(fan_out_limits if fan_out_limits is not None else base.get("fanOutLimits"))
        if limits is not None:
            base["fanOutLimits"] = limits
        # `jsNodeIds` is the older name of `hostNodeIds`; the engine refuses both at once.
        host_node_ids = set(base.pop("jsNodeIds", None) or []) | set(
            base.pop("hostNodeIds", None) or []
        )
        base["hostNodeIds"] = sorted(host_node_ids | set(self._nodes))
        base["jsToolNames"] = sorted(set(base.get("jsToolNames") or []) | set(self._tools))
        self._base = base

    def run(
        self,
        initial_data: Optional[Mapping[str, Any]] = None,
        *,
        run_id: Optional[str] = None,
        inbox: Optional[Mapping[str, List[Any]]] = None,
        is_cancelled: Optional[Callable[[], bool]] = None,
        stream_tokens: bool = False,
        checkpointer: Optional[Checkpointer] = None,
    ) -> Dict[str, Any]:
        """Start a run.

        Args:
            initial_data: Channel values seeding the run.
            run_id: A stable run id. Defaults to a generated one.
            inbox: Inputs to queue per node id (``send``).
            is_cancelled: Polled at every node boundary; returning ``True``
                stops the run there with status ``"cancelled"``, its last
                checkpoint intact.
            stream_tokens: Stream each agent's reply as it is generated:
                ``on_event`` receives ``{"type": "token_delta", "nodeId",
                "messageId", "delta"}`` events. The run's result is the same
                either way.
            checkpointer: Keeps every checkpoint the run writes, before the run
                goes on (see :class:`Checkpointer`).
        """
        spec = {
            **self._base,
            "runId": run_id or f"run_{uuid.uuid4()}",
            "initialData": dict(initial_data or {}),
            "inbox": dict(inbox or {}),
            "streamTokens": stream_tokens,
        }
        return self._call(_native.engine_run, spec, is_cancelled, checkpointer)

    def resume(
        self,
        state: Mapping[str, Any],
        *,
        approved_tools: Optional[List[Mapping[str, Any]]] = None,
        approval_records: Optional[Dict[str, Any]] = None,
        is_cancelled: Optional[Callable[[], bool]] = None,
        checkpointer: Optional[Checkpointer] = None,
    ) -> Dict[str, Any]:
        """Resume a suspended run from its state (past a gate, a timer, an interrupt).

        Args:
            state: The suspended run's state.
            approved_tools: Tools to unlock, as for :meth:`approve_and_resume`.
            is_cancelled: As for :meth:`run`.
            checkpointer: As for :meth:`run`.
        """
        spec = {**self._base, "state": dict(state)}
        if approved_tools:
            spec["approvedTools"] = [dict(tool) for tool in approved_tools]
        if approval_records is not None:
            spec["approvalRecords"] = approval_records
        return self._call(_native.engine_resume, spec, is_cancelled, checkpointer)

    def approve_and_resume(
        self,
        state: Mapping[str, Any],
        approved_tools: List[Mapping[str, Any]],
        *,
        is_cancelled: Optional[Callable[[], bool]] = None,
        checkpointer: Optional[Checkpointer] = None,
    ) -> Dict[str, Any]:
        """Grant tools, then resume.

        Args:
            state: The suspended run's state.
            approved_tools: ``[{"name", "requestedBy", "resolvedBy"}]``. The
                engine refuses a grant whose approver is empty or requested it.
            is_cancelled: As for :meth:`run`.
            checkpointer: As for :meth:`run`.
        """
        spec = {
            **self._base,
            "state": dict(state),
            "approvedTools": [dict(tool) for tool in approved_tools],
        }
        return self._call(_native.engine_approve_and_resume, spec, is_cancelled, checkpointer)

    def signal(
        self,
        state: Mapping[str, Any],
        name: str,
        payload: Any = None,
        *,
        is_cancelled: Optional[Callable[[], bool]] = None,
        checkpointer: Optional[Checkpointer] = None,
    ) -> Dict[str, Any]:
        """Deliver signal ``name`` to a run waiting on it, then resume it."""
        spec = {**self._base, "state": dict(state)}
        return self._call(
            lambda spec_json, *callbacks: _native.engine_signal(
                spec_json, name, json.dumps(payload), *callbacks
            ),
            spec,
            is_cancelled,
            checkpointer,
        )

    def replay(
        self, state: Mapping[str, Any], checkpoint_id: str, replay_journal: str
    ) -> Dict[str, Any]:
        """Re-derive a recorded run from ``state`` with its ``replay_journal``.

        Model outputs, tool results and step results come from the recording:
        no model, tool or step of yours is called. Conditions are evaluated, as
        they route the run. A replay that reaches what its recording has no
        result for diverged: it raises :class:`RunError`.
        """
        spec = {**self._base, "state": dict(state), "replayJournal": replay_journal}
        try:
            result = _native.engine_replay(
                json.dumps(spec),
                checkpoint_id,
                self._stub_node,
                self._on_condition,
                self._forward_event,
            )
        except ValueError as error:
            raise RunError(str(error)) from error
        return json.loads(result)

    # -- callbacks ----------------------------------------------------------

    def _call(
        self,
        entry: Callable[..., str],
        spec: Dict[str, Any],
        is_cancelled: Optional[Callable[[], bool]],
        checkpointer: Optional[Checkpointer] = None,
    ):
        callbacks: List[Any] = [
            self._on_node,
            self._on_condition,
            self._forward_event,
            is_cancelled,
        ]
        if checkpointer is not None:
            # ADR 0049 D1: ask the engine for every checkpoint, and keep each one before it goes on.
            spec = {**spec, "hostCheckpointer": True}

            def on_checkpoint(checkpoint_json: str) -> None:
                checkpointer.save(json.loads(checkpoint_json))

            callbacks.append(on_checkpoint)
        try:
            result = entry(json.dumps(spec), *callbacks)
        except ValueError as error:
            raise RunError(str(error)) from error
        return json.loads(result)

    def _on_node(self, payload_json: str) -> Union[str, Dict[str, str]]:
        payload = json.loads(payload_json)
        if payload.get("kind") == "node":
            node_id = payload.get("nodeId")
            step = self._nodes.get(node_id)
            if step is None:
                return "{}"  # a plain node without a function: an empty step
            effect_key = payload.get("effectKey")
            if not effect_key:
                raise RunError(f"the engine sent no effect key for host node {node_id!r}")
            update = _synchronous(
                step(
                    HostNodeInput(
                        node_id=node_id,
                        channels=dict(payload.get("state") or {}),
                        effect_key=effect_key,
                    )
                ),
                f"host node {node_id!r}",
            )
            if update is None:
                return "{}"
            if isinstance(update, RecoveryNeedsReview):
                interruption = {"reason": RECOVERY_NEEDS_REVIEW, "callNumber": update.call_number}
                return {"interrupt": json.dumps(interruption)}
            if not isinstance(update, Mapping):
                kind = type(update).__name__
                raise TypeError(f"host node {node_id!r} must return a dict of updates, not {kind}")
            return json.dumps(dict(update))
        name = payload.get("name")
        tool = self._tools.get(name)
        if tool is None:
            return "{}"
        return json.dumps(_synchronous(tool(payload.get("input")), f"tool {name!r}"))

    @staticmethod
    def _stub_node(payload_json: str) -> str:
        # A replay serves steps and tools from its recording; nothing of yours runs.
        return "{}"

    def _on_condition(self, payload_json: str) -> bool:
        payload = json.loads(payload_json)
        name = payload.get("name")
        predicate = self._conditions.get(name)
        if predicate is None:
            raise LookupError(f"no condition function named {name!r}: pass it in conditions=")
        return bool(
            _synchronous(predicate(dict(payload.get("state") or {})), f"condition {name!r}")
        )

    def _forward_event(self, event_json: str) -> None:
        if self._on_event is not None:
            self._on_event(json.loads(event_json))


# ---------------------------------------------------------------------------
# Approvals of a catalog run (ADR 0045 D3.1)
# ---------------------------------------------------------------------------


class ApprovalNotGrantedError(RunError):
    """Raised by :func:`resume_catalog_graph` when the approval engine does not authorize it.

    A request the run waits on is still pending or unknown, a human gate or a gated tool was
    rejected (ADR 0053 D4: a refused tool gate ends the run), a request was approved by the agent
    or gate that asked for it, a tool in ``approved_tools`` has no request approved by the person
    the grant names (also when the run filed no request, or is not suspended), or the run was
    started without the engine.
    Nothing ran.

    Attributes:
        run_id: The run.
        problems: One line per reason.
    """

    def __init__(self, run_id: str, problems: List[str]) -> None:
        super().__init__(f"run {run_id!r} can't resume yet: {'; '.join(problems)}.")
        self.run_id = run_id
        self.problems = problems


class ApprovalRefusedError(RunError):
    """Raised by :func:`run_catalog_graph` / :func:`resume_catalog_graph` with an approval engine
    when the run waits on something no person can decide (ADR 0045 rev. 1, R6).

    Today: a tool approval in a subgraph's child run. No grant can reach a child run yet, so
    approving it would loop the run. Nothing is filed: catch the error, fail the run with
    ``reason``, and do not retry it.

    ``state`` and ``outcome`` hold every channel of the run, personal data included: never log
    them as they are. The message (``str(error)``, ``error.args``) and ``reason`` carry no run
    data.

    Attributes:
        run_id: The run.
        reason: Why the run cannot wait for an approval.
        state: The run's state as it stopped.
        outcome: The run's outcome (``state``, ``status``, ``replayJournal``…) when the run had
            executed before it was refused; keep its journal as for any other run. ``None`` when
            a resume is refused before anything runs.
    """

    def __init__(
        self,
        run_id: str,
        reason: str,
        state: Mapping[str, Any],
        outcome: Optional[Dict[str, Any]] = None,
    ) -> None:
        super().__init__(f"run {run_id!r} cannot wait for an approval: {reason}.")
        self.run_id = run_id
        self.reason = reason
        self.state = state
        self.outcome = outcome


class ApprovalSelfApprovalError(ValueError):
    """Raised by :class:`InMemoryApprovalEngine` when someone resolves their own request."""


class Checkpointer(Protocol):
    """Where a run's checkpoints are kept (ADR 0049 D1).

    The engine calls ``save`` with every checkpoint the run writes — node
    completion, state change, suspension, cancellation, failure — and waits for
    it before the run goes on, so a process that dies mid-run can resume from the
    last one instead of starting over. An exception from ``save`` stops the run:
    the call raises :class:`RunError`.
    """

    def save(self, checkpoint: Dict[str, Any]) -> None:
        """Keep one checkpoint: ``{"id", "runId", "graphState", "createdAt"}``."""
        ...


class ApprovalEngine(Protocol):
    """Where a catalog run's approval requests are stored: the two methods the runner calls."""

    def request(
        self, *, run_id: str, node_id: str, requested_by: str, subject: Mapping[str, Any],
        producer: Optional[str] = None, supersedes_approval_id: Optional[str] = None,
        change_round: int = 0,
    ) -> Mapping[str, Any]:
        """Return the stored request with an opaque ID distinct from its parent.

        Persist the parent and round for revisions. Retries must return the same
        successor even after resolution (ADR 0062).
        """
        ...

    def get_by_id(self, request_id: str) -> Optional[Mapping[str, Any]]:
        """Return the stored request (``"run_id"``, ``"node_id"``, ``"status"``, ``"subject"``, ``"requested_by"``,
        ``"resolved_by"``), or ``None``."""
        ...


class InMemoryApprovalEngine:
    """Approval requests kept in memory — for development and tests.

    The catalog runner calls two methods; implement them over your database in production:

    * ``request(*, run_id, node_id, requested_by, subject)`` stores a pending request and
      returns it as a dict with its ``"id"``;
    * ``get_by_id(request_id)`` returns the stored request — ``"run_id"``, ``"node_id"``, ``"status"`` (``"pending"``,
      ``"approved"``, ``"rejected"`` or ``"changes_requested"``), ``"subject"``, ``"requested_by"``, ``"resolved_by"`` —
      or ``None``.

    ``approve``, ``reject``, ``request_changes`` and ``get_pending`` are for the people who decide. Each request is
    resolved once, and never by its requester.
    """

    def __init__(self) -> None:
        self._requests: Dict[str, Dict[str, Any]] = {}

    def request(
        self, *, run_id: str, node_id: str, requested_by: str, subject: Mapping[str, Any],
        producer: Optional[str] = None, supersedes_approval_id: Optional[str] = None,
        change_round: int = 0,
    ) -> Dict[str, Any]:
        request_id = (f"{supersedes_approval_id}:revision" if supersedes_approval_id
                      else f"approval-{uuid.uuid4()}")
        if request_id in self._requests:
            return dict(self._requests[request_id])
        stored = {
            "id": request_id,
            "producer": producer,
            "supersedes_approval_id": supersedes_approval_id,
            "change_round": change_round,
            "run_id": run_id,
            "node_id": node_id,
            "requested_by": requested_by,
            "subject": dict(subject),
            "status": "pending",
            "resolved_by": None,
            "rejection_reason": None,
            "change_request": None,
        }
        self._requests[stored["id"]] = stored
        return dict(stored)

    def approve(self, request_id: str, resolved_by: str) -> Dict[str, Any]:
        return self._resolve(request_id, resolved_by, "approved", None)

    def reject(self, request_id: str, resolved_by: str, reason: str) -> Dict[str, Any]:
        return self._resolve(request_id, resolved_by, "rejected", reason)

    def request_changes(self, request_id: str, resolved_by: str, comment: str) -> Dict[str, Any]:
        """Return a human gate proposal to its producer with ``comment`` (ADR 0062)."""
        request = self._requests[request_id]
        gate = request["subject"].get("description", "").startswith("gate:")
        if (not gate or not request["producer"] or request["change_round"] >= 3
                or not resolved_by.strip() or not comment.strip() or len(comment) > 500):
            raise ValueError(f"invalid change request for {request_id!r}")
        resolved = self._resolve(request_id, resolved_by, "changes_requested", None)
        self._requests[request_id]["change_request"] = comment
        return {**resolved, "change_request": comment}

    def get_pending(self, run_id: Optional[str] = None) -> List[Dict[str, Any]]:
        return [
            dict(stored)
            for stored in self._requests.values()
            if stored["status"] == "pending" and (run_id is None or stored["run_id"] == run_id)
        ]

    def get_by_id(self, request_id: str) -> Optional[Dict[str, Any]]:
        stored = self._requests.get(request_id)
        return None if stored is None else dict(stored)

    def _resolve(
        self, request_id: str, resolved_by: str, status: str, reason: Optional[str]
    ) -> Dict[str, Any]:
        stored = self._requests.get(request_id)
        if stored is None:
            raise KeyError(f"no approval request {request_id!r}")
        if stored["status"] != "pending":
            raise ValueError(f"approval request {request_id!r} is already {stored['status']}")
        if stored["requested_by"] == resolved_by:
            raise ApprovalSelfApprovalError(
                f"{resolved_by!r} requested {request_id!r} and cannot resolve it"
            )
        stored.update(status=status, resolved_by=resolved_by, rejection_reason=reason)
        return dict(stored)


def _file_approvals(
    definition: Mapping[str, Any],
    subgraphs: List[Dict[str, Any]],
    outcome: Dict[str, Any],
    previous_state: Optional[Mapping[str, Any]],
    engine: Optional[ApprovalEngine],
) -> Dict[str, Any]:
    """File what the engine says a suspended run waits on, and keep the ids in its state."""
    state = outcome["state"]
    plan = json.loads(
        _native.engine_catalog_approval_plan(
            json.dumps(
                {
                    "graph": dict(definition),
                    "subgraphs": subgraphs,
                    "state": state,
                    "previousState": None if previous_state is None else dict(previous_state),
                }
            )
        )
    )
    channels = dict(state.get("channels") or {})
    if plan["clearApprovalIds"]:
        channels["__approvalIds"] = []
    if engine is not None and plan.get("refusal") is not None:
        # ADR 0045 rev. 1 R6: a wait no person can decide — file nothing, the host fails the run
        # (and keeps the run's outcome: its journal).
        kept = {**state, "channels": channels}
        raise ApprovalRefusedError(
            str(state.get("runId")),
            plan["refusal"],
            kept,
            {**outcome, "state": kept, "status": kept["status"]},
        )
    if engine is not None and plan["requests"]:
        channels["__approvalIds"] = [
            str(
                engine.request(
                    run_id=request["runId"],
                    node_id=request["nodeId"],
                    requested_by=request["requestedBy"],
                    subject=request["subject"],
                    **({"producer": request["producer"]} if "producer" in request else {}),
                    **({"supersedes_approval_id": request["supersedesApprovalId"],
                        "change_round": request["changeRound"]}
                       if "supersedesApprovalId" in request else {}),
                )["id"]
            )
            for request in plan["requests"]
        ]
    return {**state, "channels": channels}


def _ensure_approvals_granted(
    definition: Mapping[str, Any],
    subgraphs: List[Dict[str, Any]],
    state: Mapping[str, Any],
    engine: ApprovalEngine,
    approved_tools: List[Mapping[str, Any]],
) -> Dict[str, Any]:
    """Refuse a resume the engine has not authorized; the approval engine is only read."""
    refusal = json.loads(
        _native.engine_catalog_approval_plan(
            json.dumps({"graph": dict(definition), "subgraphs": subgraphs, "state": dict(state)})
        )
    ).get("refusal")
    if refusal is not None:
        # ADR 0045 rev. 1 R6: refused first, before any read — the host fails the run.
        raise ApprovalRefusedError(str(state.get("runId")), refusal, state)
    approvals: Dict[str, Any] = {}
    for request_id in json.loads(_native.engine_catalog_approvals_to_check(json.dumps(state))):
        stored = engine.get_by_id(request_id)
        approvals[request_id] = (
            None
            if stored is None
            else {
                "runId": stored.get("run_id"),
                "nodeId": stored.get("node_id"),
                "status": stored.get("status"),
                "supersedesApprovalId": stored.get("supersedes_approval_id"),
                "producer": stored.get("producer"),
                "changeRound": stored.get("change_round", 0),
                "subject": stored.get("subject"),
                "requestedBy": stored.get("requested_by"),
                "resolvedBy": stored.get("resolved_by"),
                **(
                    {"changeRequest": stored["change_request"]}
                    if stored.get("change_request") is not None
                    else {}
                ),
            }
        )
    problems = json.loads(
        _native.engine_catalog_resume_problems(
            json.dumps(
                {
                    "graph": dict(definition),
                    "subgraphs": subgraphs,
                    "state": dict(state),
                    "approvedTools": [dict(tool) for tool in approved_tools],
                    "approvals": approvals,
                }
            )
        )
    )
    if problems:
        raise ApprovalNotGrantedError(str(state.get("runId")), problems)
    return approvals


# ---------------------------------------------------------------------------
# Catalog graphs (ADR 0045 D3.2)
# ---------------------------------------------------------------------------


def _conditional_edge_names(graphs: List[Mapping[str, Any]]) -> List[str]:
    names = []
    for graph in graphs:
        for edge in graph.get("edges") or []:
            if edge.get("type") == "conditional" and edge.get("condition"):
                names.append(edge["condition"])
    return names


def _children(subgraphs: Optional[List[Mapping[str, Any]]]) -> List[Dict[str, Any]]:
    return [dict(subgraph) for subgraph in subgraphs or []]


def _catalog_runner(
    definition: Mapping[str, Any],
    *,
    nodes: Optional[Mapping[str, _InterruptibleHostNode]],
    tools: Optional[Mapping[str, Callable[[Any], Any]]],
    subgraphs: Optional[List[Mapping[str, Any]]],
    provider_keys: Optional[Mapping[str, str]],
    fs_policy: Optional[List[Mapping[str, Any]]],
    fan_out_limits: Optional[Mapping[str, int]] = None,
    skills: Optional[List[Mapping[str, Any]]],
    on_event: Optional[Callable[[Dict[str, Any]], None]],
    conditions: Optional[Mapping[str, Callable[[Dict[str, Any]], bool]]] = None,
) -> GraphRunner:
    """A :class:`GraphRunner` over the spec the engine builds for a catalog graph.

    ``conditions`` are the functions of its conditional edges (the graph
    builder's); an edge without one is not taken.
    """
    children = _children(subgraphs)
    payload = {
        "graph": dict(definition),
        "subgraphs": children,
        "hostNodes": list(nodes or {}),
        "hostTools": list(tools or {}),
        "providerKeys": dict(provider_keys or {}),
        "fsPolicy": [dict(rule) for rule in fs_policy or []],
        "skills": [dict(skill) for skill in skills or []],
    }
    try:
        payload_json = json.dumps(payload)
    except (TypeError, ValueError) as error:
        raise RunError(f"the graph is not JSON-serialisable: {error}") from error
    built = json.loads(_native.engine_spec_from_catalog(payload_json))
    if "error" in built:
        error = built["error"]
        if error.get("kind") == "hostNodeBinding":
            raise HostNodeBindingError(error["nodeId"], error["reason"])
        raise RunError(error["message"])
    for warning in built["warnings"]:
        _warnings.warn(warning, RuntimeWarning, stacklevel=3)
    # A saved graph carries no condition functions: as in the TypeScript catalog runner, a
    # conditional edge without one is never taken.
    predicates: Dict[str, Callable[[Dict[str, Any]], bool]] = {
        name: (lambda channels: False)
        for name in _conditional_edge_names([payload["graph"], *children])
    }
    predicates.update(conditions or {})
    return GraphRunner(
        built["spec"], fan_out_limits=fan_out_limits, nodes=nodes, tools=tools, conditions=predicates, on_event=on_event
    )


def _started(
    definition: Mapping[str, Any],
    children: List[Dict[str, Any]],
    outcome: Dict[str, Any],
    approval_engine: Optional[ApprovalEngine],
) -> Dict[str, Any]:
    """A run's outcome once its approvals are filed."""
    state = _file_approvals(definition, children, outcome, None, approval_engine)
    return {**outcome, "state": state, "status": state["status"]}


def _resumed(
    definition: Mapping[str, Any],
    children: List[Dict[str, Any]],
    outcome: Dict[str, Any],
    previous: Mapping[str, Any],
    approval_engine: Optional[ApprovalEngine],
) -> Dict[str, Any]:
    """A resume's outcome once the approvals of its new wait are filed."""
    state = _file_approvals(definition, children, outcome, previous, approval_engine)
    return {**outcome, "state": state, "status": state["status"]}


def run_catalog_graph(
    definition: Mapping[str, Any],
    *,
    initial_data: Optional[Mapping[str, Any]] = None,
    run_id: Optional[str] = None,
    nodes: Optional[Mapping[str, _InterruptibleHostNode]] = None,
    tools: Optional[Mapping[str, Callable[[Any], Any]]] = None,
    subgraphs: Optional[List[Mapping[str, Any]]] = None,
    provider_keys: Optional[Mapping[str, str]] = None,
    fs_policy: Optional[List[Mapping[str, Any]]] = None,
    fan_out_limits: Optional[Mapping[str, int]] = None,
    skills: Optional[List[Mapping[str, Any]]] = None,
    on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
    is_cancelled: Optional[Callable[[], bool]] = None,
    approval_engine: Optional[ApprovalEngine] = None,
    stream_tokens: bool = False,
    checkpointer: Optional[Checkpointer] = None,
) -> Dict[str, Any]:
    """Run a saved graph (a catalog graph) to completion or suspension.

    The graph's nodes carry their settings in ``metadata``: ``agent`` (an agent
    node), ``component`` (a component) or ``mapAgents`` (a fan-out). The engine
    reads them, as for the TypeScript ``runCatalogGraph``; human gates and
    subgraph nodes run on the engine too. Any other node is a plain step: yours
    when you bind it in ``nodes``, an empty update otherwise. Conditional edges
    have no functions on this path and are not taken.

    Args:
        definition: The graph definition (a dict).
        initial_data: Channel values seeding the run.
        run_id: A stable run id. Defaults to a generated one.
        nodes: ``{node_id: fn(HostNodeInput) -> dict}`` for plain steps of the
            graph or its subgraphs (see :class:`GraphRunner`).
        tools: ``{name: fn(input) -> result}`` backing the tools agents call.
        subgraphs: The definitions the graph's ``subgraph`` nodes name.
        provider_keys: Per-provider API keys (``{"anthropic": ...}``), used
            before the environment's.
        fs_policy: Per-path filesystem rules (``[{"glob", "verb"}]``) for agents
            that use the governed filesystem. Default: read-only.
        skills: The skills agents may select from.
        on_event: Called with every run lifecycle event. A ``mapAgents`` node
            also reports each sub-agent: ``spawn_started`` (with its ``item``),
            then ``spawn_completed``, ``spawn_failed`` or ``spawn_suspended``,
            keyed by ``spawnId`` (the item's index). Not kept in checkpoints.
        is_cancelled: Polled at every node boundary; ``True`` stops the run
            there with status ``"cancelled"``.
        approval_engine: Where the run's approval requests are stored (see
            :class:`InMemoryApprovalEngine`). When the run suspends, the engine
            files one request per gated tool an agent asked for and one for the
            human gate it stopped at, and keeps their ids in the state's
            ``__approvalIds`` channel. Pass the same one to
            :func:`resume_catalog_graph`. A run that suspends on a tool approval
            in a subgraph's child run files nothing and raises
            :class:`ApprovalRefusedError` (ADR 0045 rev. 1 R6).
        stream_tokens: Stream agents' replies as ``token_delta`` events to
            ``on_event`` (see :meth:`GraphRunner.run`).
        checkpointer: Keeps every checkpoint the run writes, before the run goes
            on, so a process that dies mid-run can resume from the last one (see
            :class:`Checkpointer`). An exception from its ``save`` stops the run.

    Returns:
        The outcome, as :class:`GraphRunner` returns it: ``state``, ``status``,
        ``pendingApprovals``, and when recording ``replayJournal`` and
        ``entryState``.

    Raises:
        HostNodeBindingError: When a ``nodes`` id is not a plain step.
        RunError: When the engine refuses the graph or a setting on a node.
    """
    runner = _catalog_runner(
        definition,
        nodes=nodes,
        tools=tools,
        subgraphs=subgraphs,
        provider_keys=provider_keys,
        fs_policy=fs_policy,
        fan_out_limits=fan_out_limits,
        skills=skills,
        on_event=on_event,
    )
    outcome = runner.run(
        initial_data,
        run_id=run_id,
        is_cancelled=is_cancelled,
        stream_tokens=stream_tokens,
        checkpointer=checkpointer,
    )
    return _started(definition, _children(subgraphs), outcome, approval_engine)


def resume_catalog_graph(
    definition: Mapping[str, Any],
    state: Mapping[str, Any],
    *,
    approved_tools: Optional[List[Mapping[str, Any]]] = None,
    nodes: Optional[Mapping[str, _InterruptibleHostNode]] = None,
    tools: Optional[Mapping[str, Callable[[Any], Any]]] = None,
    subgraphs: Optional[List[Mapping[str, Any]]] = None,
    provider_keys: Optional[Mapping[str, str]] = None,
    fs_policy: Optional[List[Mapping[str, Any]]] = None,
    fan_out_limits: Optional[Mapping[str, int]] = None,
    skills: Optional[List[Mapping[str, Any]]] = None,
    on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
    is_cancelled: Optional[Callable[[], bool]] = None,
    approval_engine: Optional[ApprovalEngine] = None,
    checkpointer: Optional[Checkpointer] = None,
) -> Dict[str, Any]:
    """Resume a suspended catalog run from its saved ``state``.

    Pass the same ``nodes``, ``tools`` and ``subgraphs`` as the run: they are
    code, not state. ``approved_tools`` (``[{"name", "requestedBy",
    "resolvedBy"}]``) unlocks tools a person approved; the engine refuses a
    grant whose approver is empty or requested it. Other arguments as for
    :func:`run_catalog_graph`.

    With ``approval_engine``, the resume first checks it and raises
    :class:`ApprovalNotGrantedError` before anything runs when a request the
    run waits on is still pending, a human gate or a gated tool was rejected
    (ADR 0053 D4), a request was approved by the agent or gate that asked for it, a granted tool has no
    request approved by the person the grant names, or the run was started
    without the engine. A run that suspends again files its new requests. A run
    that waits on something no person can decide (a tool approval in a child
    run, ADR 0045 rev. 1 R6) raises :class:`ApprovalRefusedError`: fail it with
    its ``reason``.
    """
    children = _children(subgraphs)
    approval_records = None
    if approval_engine is not None:
        approval_records = _ensure_approvals_granted(
            definition, children, state, approval_engine, approved_tools or []
        )
    runner = _catalog_runner(
        definition,
        nodes=nodes,
        tools=tools,
        subgraphs=subgraphs,
        provider_keys=provider_keys,
        fs_policy=fs_policy,
        fan_out_limits=fan_out_limits,
        skills=skills,
        on_event=on_event,
    )
    outcome = runner.resume(
        state,
        approved_tools=approved_tools,
        approval_records=approval_records,
        is_cancelled=is_cancelled,
        checkpointer=checkpointer,
    )
    return _resumed(definition, children, outcome, state, approval_engine)


def replay_catalog_graph(
    definition: Mapping[str, Any],
    state: Mapping[str, Any],
    checkpoint_id: str,
    replay_journal: str,
    *,
    subgraphs: Optional[List[Mapping[str, Any]]] = None,
    provider_keys: Optional[Mapping[str, str]] = None,
    fs_policy: Optional[List[Mapping[str, Any]]] = None,
    fan_out_limits: Optional[Mapping[str, int]] = None,
    skills: Optional[List[Mapping[str, Any]]] = None,
    on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
) -> Dict[str, Any]:
    """Re-derive a recorded catalog run from ``state`` with its ``replay_journal``.

    ``state`` is the run's ``entryState`` (or a later saved state) and
    ``replay_journal`` its ``replayJournal``, both returned by a run made with
    ``AILU_LLM_RECORD=1``. Model outputs, tool results and step results come
    from the recording: nothing is called again, so this takes no ``nodes`` or
    ``tools``. ``pendingApprovals`` in the outcome are the approvals the
    re-derivation asked for.

    Raises:
        RunError: When the replay reaches what its recording has no result for.
    """
    runner = _catalog_runner(
        definition,
        nodes=None,
        tools=None,
        subgraphs=subgraphs,
        provider_keys=provider_keys,
        fs_policy=fs_policy,
        fan_out_limits=fan_out_limits,
        skills=skills,
        on_event=on_event,
    )
    return runner.replay(state, checkpoint_id, replay_journal)


# The graph builder and the embeddings helpers need everything above; imported last.
from .builder import CompiledGraph, GraphBuilder, Tool, create_graph  # noqa: E402
from .embeddings import (  # noqa: E402
    Embeddings,
    VectorStore,
    cosine_similarity,
    create_embeddings,
    create_vector_store,
)
