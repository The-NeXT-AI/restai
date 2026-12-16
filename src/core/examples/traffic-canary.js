// No request payloads, credentials or host APIs. Indices refer to the default order.
export const routing = {
  plan(input, options) {
    const { canary, basis_points } = options;
    if (typeof canary !== "string" || !Number.isInteger(basis_points) ||
        basis_points < 0 || basis_points > 10000) {
      throw new Error("Invalid rollout configuration");
    }
    const order = [];
    let experiment = -1;
    for (const [i, candidate] of input.candidates.entries()) {
      if (candidate.id === canary) {
        if (candidate.tier !== 0) throw new Error("Canary must be in the primary tier");
        experiment = i;
      } else {
        order.push(i);
      }
    }
    if (experiment >= 0 && input.bucket < basis_points) order.unshift(experiment);
    return { decision: "apply", order, max_attempts: 1 };
  },
};
