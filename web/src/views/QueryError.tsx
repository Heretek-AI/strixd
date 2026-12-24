import { Banner } from "../ui/Banner";
import { Button } from "../ui/Button";

/// Query failure panel (S-47: rendered via Banner tone="err").
export function QueryError({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <Banner tone="err">
      <p>{message}</p>
      <Button variant="danger" className="mt-3" onClick={onRetry}>
        Retry
      </Button>
    </Banner>
  );
}
