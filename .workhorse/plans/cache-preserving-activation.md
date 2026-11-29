# Cache-preserving policy activation

Update the revision and pin specs so the existing new-and-cold-lanes scope also adopts the active revision when resolving the request produces the same cache identity.
Keep the pinned revision for warm or unknown lanes when the active policy cannot route the request or changes the cache identity.
Leave explicit new-lanes and forced immediate activation unchanged.

Resolve the active policy before arbitrating the pin and reuse the existing binding, effective model and account comparison.
If an adopted route continues to a fallback candidate, apply the crossed edge's cache consent to the final destination and retain the activation fence for the eventual pin write.
Do not relax binding affinity or quota's spend restrictions.
