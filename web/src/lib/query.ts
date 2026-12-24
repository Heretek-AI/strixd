import { COPY } from "../copy";
import { type ApiError, errorMessage, isApiError } from "./errors";

/// Maps a query/mutation failure to the user-facing reason
/// (S-48): store-unconfigured and auth/not-found states get
/// stable copy instead of the raw gateway envelope message;
/// everything else falls back to `errorMessage`.
export function reasonFor(error: unknown): string {
  if (isApiError(error)) {
    const apiError: ApiError = error;
    if (apiError.code === "store_not_configured") {
      return COPY.states.storeNotConfigured;
    }
    if (apiError.status === 401) {
      return COPY.states.tokenRequired;
    }
    if (apiError.status === 404) {
      return COPY.states.notAvailable;
    }
  }
  return errorMessage(error);
}
