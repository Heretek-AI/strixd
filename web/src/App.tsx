export function formatMemoryGiB(bytes: number): string {
  const gib = bytes / (1024 * 1024 * 1024);
  return `${gib.toFixed(1)} GiB`;
}

export function App() {
  return (
    <main className="mx-auto max-w-5xl p-8">
      <h1 className="text-2xl font-semibold tracking-tight">strixd</h1>
      <p className="mt-2 text-sm text-zinc-400">
        AMD Strix Halo (gfx1151) inference control plane — scaffold ready.
      </p>
    </main>
  );
}
