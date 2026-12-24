import { Component, type ErrorInfo, type ReactNode } from "react";
import { errorMessage } from "../lib/errors";

interface ErrorBoundaryProps {
  children: ReactNode;
  /// View name whose change resets a caught error (the shell also
  /// remounts the boundary via `key`, so this covers reuse without
  /// a remount).
  resetKey?: string;
  onReset?: () => void;
}

interface ErrorBoundaryState {
  hasError: boolean;
  error: unknown;
  resetKey: string | undefined;
}

/// One boundary around the active view: a throwing view shows the
/// fallback and the shell/nav keep working. Retry resets the
/// boundary so the view remounts and its queries refetch.
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = { hasError: false, error: null, resetKey: this.props.resetKey };

  static getDerivedStateFromError(error: unknown): Partial<ErrorBoundaryState> {
    return { hasError: true, error };
  }

  static getDerivedStateFromProps(
    props: ErrorBoundaryProps,
    state: ErrorBoundaryState,
  ): Partial<ErrorBoundaryState> | null {
    if (props.resetKey !== state.resetKey) {
      return { hasError: false, error: null, resetKey: props.resetKey };
    }
    return null;
  }

  componentDidCatch(error: unknown, info: ErrorInfo): void {
    // Deliberate: the boundary is the last place a render failure can be logged.
    // biome-ignore lint/suspicious/noConsole: error boundary logging is intentional
    console.error("View failed to render", error, info.componentStack);
  }

  reset = (): void => {
    this.setState({ hasError: false, error: null });
    this.props.onReset?.();
  };

  render(): ReactNode {
    if (this.state.hasError) {
      return (
        <div
          className="rounded-lg border border-err-line bg-err-subtle/40 p-4 text-sm text-err-2"
          role="alert"
        >
          <p className="font-medium">This view ran into a problem.</p>
          <p className="mt-1">{errorMessage(this.state.error)}</p>
          <button
            type="button"
            onClick={this.reset}
            className="mt-3 rounded-md bg-err-deep px-3 py-1.5 text-sm font-medium text-err-3 hover:bg-err-hover"
          >
            Retry
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}
