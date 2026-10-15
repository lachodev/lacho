import { StrictMode, Suspense, lazy } from "react";
import { createRoot } from "react-dom/client";
import { BrowserRouter, Link, Route, Routes } from "react-router";
import { Activity, Rocket } from "lucide-react";
import { format } from "date-fns";
import { cn } from "@/lib/cn";
import "./index.css";

const Settings = lazy(() => import("./settings"));

function Home() {
  return (
    <section className={cn("card", "home")}>
      <Rocket size={16} /> Deployed {format(new Date(0), "yyyy-MM-dd")}
    </section>
  );
}

function App() {
  return (
    <BrowserRouter>
      <nav>
        <Link to="/">
          <Activity size={16} /> {import.meta.env.VITE_APP_NAME}
        </Link>
        <Link to="/settings">Settings</Link>
      </nav>
      <Suspense fallback={<p>Loading</p>}>
        <Routes>
          <Route path="/" element={<Home />} />
          <Route path="/settings" element={<Settings />} />
        </Routes>
      </Suspense>
    </BrowserRouter>
  );
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
