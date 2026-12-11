// Homepage illustration: switching branches restores large files from the
// local cache. Sizes and object ids are illustrative.
export const BranchSwitch = () => {
  const branches = ["main", "experiment"];
  const files = [
    { path: "encoder.safetensors", size: "4.2 GB", main: "9f2c1a7", experiment: "c7e55d0" },
    { path: "decoder.safetensors", size: "3.9 GB", main: "41d08be", experiment: "b03a9e4" },
    { path: "vocab.json", size: "2 MB", main: "5a1e7f2", experiment: "5a1e7f2" },
  ];
  // `run` counts switches; it re-keys the changed rows to replay their animation.
  const [{ branch, run }, setState] = useState({ branch: "main", run: 0 });
  const root = useRef(null);

  const switchTo = (next) =>
    setState((state) =>
      state.branch === next ? state : { branch: next, run: state.run + 1 },
    );

  // Play once when the strip scrolls into view, unless motion is unwelcome.
  useEffect(() => {
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    let timer;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (!entry.isIntersecting) return;
        observer.disconnect();
        timer = setTimeout(() => switchTo("experiment"), 700);
      },
      { threshold: 0.6 },
    );
    observer.observe(root.current);
    return () => {
      observer.disconnect();
      clearTimeout(timer);
    };
  }, []);

  return (
    <div className="gat-home-switch" ref={root}>
      <div className="gat-home-switch-control">
        <code>git switch</code>
        <div className="gat-home-switch-toggle" role="group" aria-label="Branch">
          {branches.map((name) => (
            <button
              key={name}
              type="button"
              aria-pressed={branch === name}
              onClick={() => switchTo(name)}
            >
              {name}
            </button>
          ))}
        </div>
      </div>
      <ul className="gat-home-switch-files" aria-live="polite">
        {files.map((file, order) => {
          const changed = file.main !== file.experiment;
          return (
            <li
              key={changed ? `${file.path}-${run}` : file.path}
              className={changed && run > 0 ? "is-restoring" : undefined}
              style={{ "--gat-home-switch-order": order }}
            >
              <span className="gat-home-switch-path">{file.path}</span>
              <span className="gat-home-switch-size">{file.size}</span>
              <code className="gat-home-switch-oid">{file[branch]}</code>
              <span className="gat-home-switch-state">
                {changed ? "from cache" : "unchanged"}
              </span>
            </li>
          );
        })}
      </ul>
    </div>
  );
};
