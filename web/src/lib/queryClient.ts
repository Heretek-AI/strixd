import { QueryClient } from "@tanstack/react-query";
import { isApiError } from "./errors";

/// Default query retry policy: retry once, except on a 401 `ApiError`
/// (an auth refusal will not heal by retrying immediately). TanStack
/// v5 passes the count of failures so far — 0 on the first failure —
/// so `failureCount < 1` allows exactly one retry (two attempts).
export function shouldRetry(failureCount: number, error: unknown): boolean {
  if (isApiError(error) && error.status === 401) {
    return false;
  }
  return failureCount < 1;
}

export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 30_000,
      gcTime: 5 * 60_000,
      refetchOnWindowFocus: false,
      retry: shouldRetry,
    },
    mutations: {
      retry: 0,
    },
  },
});
