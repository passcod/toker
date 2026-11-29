# Workflow friction

This log records operator goals and the places Toker makes them hard to achieve.
It is not a specification.

## Route Haiku requests to Haiku, then Luna, then OpenRouter

**Goal:** Send existing Haiku requests from a Messages client to native Haiku when available, then to Luna on the Codex subscription, then to a chosen Haiku-class OpenRouter model, without changing the client's model names or routing for other models.

**Friction:** The operator has to build a route under Routes, add the two fallbacks separately, then switch to Rewrites and point a Haiku glob at the route.
The new rewrite form defaults to `openai_chat`, even when the intended traffic speaks Messages.
The operator must distinguish the client protocol from each candidate's upstream binding, turn on fallback before send on both edges, choose a cache policy on both, and allow billed spend on the OpenRouter edge.
The default `preserve_warm` cannot be saved on those cross-provider edges.
An existing exact presentation can take precedence over the rewrite, so a saved rewrite does not necessarily catch the request.

**Observed blocker:** The editor reported “The binding does not serve this protocol, so a request on it could never reach the offer.”
The same diagnostic is used when a route referenced by a rewrite contains an incompatible candidate, but it does not name the incompatible candidate or binding, or the protocol against which it was checked.
The operator believed they had selected the Messages scope and compatible bindings; the rejected form was not inspected, so the actual mismatch is unconfirmed.
The active policy snapshot cannot show a draft that was refused on save.

**Better experience:** Let the operator start with a request or model pattern and configure the ordered candidates in the same flow, with explicit choices for cache loss and starting billed spend.
Show the matched rule or presentation and the resolved protocol, and identify the exact incompatible candidate and the bindings that would work instead.
Keep the rejected draft inspectable so diagnosing a refusal does not depend on reconstructing it from the live policy.
