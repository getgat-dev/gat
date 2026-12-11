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
  const [copied, setCopied] = useState(false);
  const { command } = options[selected];

  // Start on the visitor's platform.
  useEffect(() => {
    if (/Windows/.test(navigator.userAgent)) {
      setSelected(options.findIndex((option) => option.label === "Windows"));
    }
  }, []);

  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(timer);
  }, [copied]);

  const select = (index) => {
    setSelected(index);
    setCopied(false);
  };

  const copy = () => navigator.clipboard.writeText(command).then(() => setCopied(true));

  return (
    <div className="gat-home-install">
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
      <div className="gat-home-install-bar">
        <span
          className="gat-home-install-command"
          role="group"
          aria-label="Install command"
          translate="no"
          tabIndex={0}
        >
          {command}
        </span>
        <button type="button" onClick={copy} aria-live="polite">
          {copied ? "Copied" : "Copy"}
        </button>
      </div>
    </div>
  );
};
