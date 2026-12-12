// Homepage install bar: one command per platform with a copy button.
export const InstallCommand = () => {
  const options = [
    {
      label: "macOS / Linux",
      command: "curl -fsSL https://getgat.dev/install.sh | sh",
    },
    {
      label: "Windows",
      command: "& ([scriptblock]::Create((irm https://getgat.dev/install.ps1)))",
    },
    {
      label: "Source",
      command: "cargo install --locked --bin gat --git https://github.com/getgat-dev/gat gat",
    },
  ];
  const [selected, setSelected] = useState(0);
  const [feedback, setFeedback] = useState("");
  const { command } = options[selected];

  // Start on the visitor's platform.
  useEffect(() => {
    if (/Windows/.test(navigator.userAgent)) {
      setSelected(options.findIndex((option) => option.label === "Windows"));
    }
  }, []);

  useEffect(() => {
    if (feedback !== "Copied") return;
    const timer = setTimeout(() => setFeedback(""), 3000);
    return () => clearTimeout(timer);
  }, [feedback]);

  const select = (index) => {
    setSelected(index);
    setFeedback("");
  };

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(command);
      setFeedback("Copied");
    } catch {
      setFeedback("Copy failed. Select the command to copy it manually.");
    }
  };

  return (
    <div className="gat-home-install">
      <div className="gat-home-install-bar">
        <div className="gat-home-install-tabs" role="group" aria-label="Install method">
          {options.map((option, index) => (
            <button
              key={option.label}
              type="button"
              aria-pressed={index === selected}
              onClick={() => select(index)}
            >
              {option.label}
            </button>
          ))}
        </div>
        <button
          className="gat-home-install-copy"
          type="button"
          onClick={copy}
          aria-label={feedback === "Copied" ? "Copied" : "Copy install command"}
        >
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden="true">
            {feedback === "Copied" ? (
              <path d="m4 12 5 5L20 6" />
            ) : (
              <path d="M9 8h11v13H9zM15 5V3H4v13h2" />
            )}
          </svg>
          <span>{feedback === "Copied" ? "Copied" : "Copy"}</span>
        </button>
      </div>
      <span
        key={selected}
        className="gat-home-install-command"
        role="group"
        aria-label="Install command"
        translate="no"
        tabIndex={0}
      >
        {command}
      </span>
      <div role="status" className={!feedback || feedback === "Copied" ? "sr-only" : "gat-home-note"}>
        {feedback}
      </div>
    </div>
  );
};
