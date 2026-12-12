// The file size and object IDs illustrate a local cache hit.
export const BranchSwitch = () => {
  const versions = { main: "9f2c1a7", experiment: "c7e55d0" };
  const [selection, setSelection] = useState(null);
  const branch = selection ?? "main";

  return (
    <div className="gat-home-switch">
      <div>
        <h2 id="gat-home-speed" className="gat-home-heading">Built for speed</h2>
        <p className="gat-home-note">
          Switch branches to restore a different version of the model from the local cache.
          No repeat download needed.
        </p>
        <div className="gat-home-switch-toggle" role="group" aria-label="Branch">
          {Object.keys(versions).map((name) => (
            <button
              key={name}
              type="button"
              aria-pressed={branch === name}
              onClick={() => setSelection(name)}
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                {branch === name ? (
                  <path d="m5 12 4 4L19 6" />
                ) : (
                  <g>
                    <path d="M6 3v12m0 0c0-6 12 0 12-7" />
                    <circle cx="6" cy="18" r="3" />
                    <circle cx="18" cy="5" r="3" />
                  </g>
                )}
              </svg>
              {name}
            </button>
          ))}
        </div>
        <div className="gat-home-switch-terminal">
          <code>git switch {branch}</code>
          <div role="status">
            <div key={branch} className={selection ? "gat-home-switch-file is-restoring" : "gat-home-switch-file"}>
              <span className="gat-home-switch-path">models/encoder.safetensors</span>
              <span className="gat-home-switch-id">Version {versions[branch]}</span>
              <span className="gat-home-switch-state">Restored from cache</span>
            </div>
          </div>
        </div>
      </div>
      <div className="gat-home-art" aria-hidden="true">
        <div className="gat-home-label gat-home-label-git">
          gat.lock<span>{branch}</span>
        </div>
        <div className="gat-home-label gat-home-label-storage">
          encoder.safetensors<span>4.2 GB · {versions[branch]}</span>
        </div>
      </div>
    </div>
  );
};
