import { useEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import "./index.css";

function App() {
  const [notes, setNotes] = useState<string[]>([]);
  useEffect(() => {
    fetch("/api/pg/notes")
      .then((r) => r.json())
      .then((rows: string[]) => setNotes(rows));
  }, []);
  return (
    <main>
      <h1>Notes</h1>
      <ul>
        {notes.map((note) => (
          <li key={note}>{note}</li>
        ))}
      </ul>
    </main>
  );
}

createRoot(document.getElementById("root")!).render(<App />);
