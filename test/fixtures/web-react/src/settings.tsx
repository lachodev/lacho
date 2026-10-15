import { useState } from "react";
import { Settings as Gear } from "lucide-react";
import styles from "./settings.module.css";

export default function Settings() {
  const [n, setN] = useState(0);
  return (
    <section className={styles.panel}>
      <Gear size={16} />
      <button onClick={() => setN(n + 1)}>Saved {n} times</button>
    </section>
  );
}
