// Mintlify replaces the initial HTML when React mounts. Read any early
// selection before that happens, then apply it to the new radio group.
export const InitialChoice = ({ name, defaultChoice, windowsDefault }) => {
  const [choice] = useState(() => {
    const selected = document.querySelector(`#gat-home input[name="${name}"]:checked`);
    if (selected) return selected.id;
    return /Windows/.test(navigator.userAgent) ? windowsDefault : defaultChoice;
  });

  useEffect(() => {
    if (choice) document.getElementById(choice).checked = true;
  }, [choice]);

  return null;
};
