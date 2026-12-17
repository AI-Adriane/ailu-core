import type { LLMProvider } from "./types.js";

export class LLMProviderNotFoundError extends Error {
  public readonly provider: LLMProvider;

  public constructor(provider: LLMProvider) {
    super(`No LLM adapter registered for provider '${provider}'.`);
    this.name = "LLMProviderNotFoundError";
    this.provider = provider;
  }
}

export class LLMValidationError extends Error {
  public readonly issues: string[];

  public constructor(issues: string[]) {
    super("Invalid LLM request.");
    this.name = "LLMValidationError";
    this.issues = issues;
  }
}

/**
 * A provider returned a non-2xx HTTP response. Carries the status only: the response body
 * can echo the API key or the prompt.
 */
export class LLMProviderError extends Error {
  public readonly status: number;

  public constructor(status: number) {
    super(`LLM provider request failed with status ${status}.`);
    this.name = "LLMProviderError";
    this.status = status;
  }
}

/** An API key with a control character inside it. Fixed message: `Headers` would quote the key in its own. */
export class LLMInvalidApiKeyError extends Error {
  public constructor() {
    super("LLM API key contains a control character.");
    this.name = "LLMInvalidApiKeyError";
  }
}

/** Trims the whitespace `Headers` trims (space, tab, CR, LF), then rejects a control character. */
export const normalizeApiKey = (apiKey: string | undefined): string | undefined => {
  const trimmed = apiKey?.replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, "");
  if (trimmed !== undefined && /\p{Cc}/u.test(trimmed)) {
    throw new LLMInvalidApiKeyError();
  }
  return trimmed;
};
