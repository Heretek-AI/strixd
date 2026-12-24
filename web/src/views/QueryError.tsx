import { COPY } from "../copy";
import { errorMessage } from "../lib/errors";
import { reasonFor } from "../lib/query";
import { Banner } from "../ui/Banner";
import { Button } from "../ui/Button";

/// Query failure panel (S-47: Banner; S-48: `error` renders via
/// `reasonFor` so store-unconfigured/auth states show stable
/// copy, `message` remains for pre-derived strings).
export function QueryError({
  message,
  error,
  onRetry,
}: {
  message?: string;
  error?: unknown;
  onRetry: () => void;
}) {
  const display = error !== undefined ? reasonFor(error) : (message ?? errorMessage(undefined));
  return (
    <Banner tone="err">
      <p>{display}</p>
      <Button variant="danger" className="mt-3" onClick={onRetry}>
        {COPY.actions.retry}
      </Button>
    </Banner>
  );
}
