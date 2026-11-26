import { FormEvent, useEffect, useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { request } from "@/lib/api";
import { message } from "@/lib/utils";

function Lockup() {
  return (
    <>
      <img src="/brand/lacho-lockup-light.png" alt="Lacho" className="h-8 dark:hidden" />
      <img src="/brand/lacho-lockup-dark.png" alt="Lacho" className="hidden h-8 dark:block" />
    </>
  );
}

function Frame({ title, description, children }: { title: string; description?: string; children: React.ReactNode }) {
  return (
    <div className="relative min-h-svh overflow-hidden bg-background">
      <div
        className="pointer-events-none absolute inset-0 opacity-70"
        style={{
          background:
            "radial-gradient(ellipse 80% 50% at 20% -10%, oklch(0.52 0.14 293 / 0.1), transparent), radial-gradient(ellipse 60% 40% at 90% 10%, oklch(0.42 0.13 293 / 0.07), transparent)",
        }}
      />
      <div className="relative flex min-h-svh items-center justify-center p-6">
        <Card className="w-full max-w-md border-border/80 shadow-lg">
          <CardHeader className="space-y-3">
            <Lockup />
            <div>
              <CardTitle className="text-xl tracking-tight">{title}</CardTitle>
              {description && <CardDescription className="mt-1.5">{description}</CardDescription>}
            </div>
          </CardHeader>
          <CardContent className="space-y-4">{children}</CardContent>
        </Card>
      </div>
    </div>
  );
}

export function Setup() {
  const [name, setName] = useState("");
  const [email, setEmail] = useState("");
  const [sent, setSent] = useState<{ url?: string; sent: boolean } | null>(null);
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);

  async function onSubmit(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    try {
      const res = await request<{ url?: string; sent: boolean }>("/api/auth/magic-link", {
        method: "POST",
        body: JSON.stringify({ email, name, signup: true }),
      });
      setSent(res);
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <Frame title="Set up Lacho" description="Create the account for this server. Sign-up closes after this.">
      <form className="space-y-4" onSubmit={onSubmit}>
        <div className="space-y-2">
          <Label htmlFor="name">Name</Label>
          <Input id="name" value={name} onChange={(e) => setName(e.target.value)} autoComplete="name" />
        </div>
        <div className="space-y-2">
          <Label htmlFor="email">Email</Label>
          <Input id="email" type="email" required value={email} onChange={(e) => setEmail(e.target.value)} autoComplete="email" placeholder="you@example.com" />
        </div>
        {error && <p className="text-sm text-destructive">{error}</p>}
        {sent && <LinkNotice {...sent} />}
        <Button type="submit" className="w-full" disabled={pending}>{pending ? "Sending…" : "Email me a link"}</Button>
      </form>
    </Frame>
  );
}

export function Login() {
  const [email, setEmail] = useState("");
  const [sent, setSent] = useState<{ url?: string; sent: boolean } | null>(null);
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);

  async function onSubmit(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    try {
      const res = await request<{ url?: string; sent: boolean }>("/api/auth/magic-link", {
        method: "POST",
        body: JSON.stringify({ email, signup: false }),
      });
      setSent(res);
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <Frame title="Sign in" description="Sign in with a magic link.">
      <form className="space-y-4" onSubmit={onSubmit}>
        <div className="space-y-2">
          <Label htmlFor="email">Email</Label>
          <Input id="email" type="email" required value={email} onChange={(e) => setEmail(e.target.value)} autoComplete="email" placeholder="you@example.com" />
        </div>
        {error && <p className="text-sm text-destructive">{error}</p>}
        {sent && <LinkNotice {...sent} />}
        <Button type="submit" variant="outline" className="w-full" disabled={pending}>{pending ? "Sending…" : "Email me a link"}</Button>
      </form>
    </Frame>
  );
}

function LinkNotice({ url, sent }: { url?: string; sent: boolean }) {
  return (
    <div className="rounded-md bg-accent px-3 py-2 text-sm text-accent-foreground">
      {sent ? (
        <p>Check your email for the sign-in link.</p>
      ) : url ? (
        <>
          <p>Mail is not configured. Use this link:</p>
          <a className="mt-1 block break-all font-mono text-xs underline" href={url}>{url}</a>
        </>
      ) : (
        <p>Mail is not configured on this server. The sign-in link is in the server log; set [mail] in lacho.toml to send it.</p>
      )}
    </div>
  );
}

let verifying = "";

export function Verify() {
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const [error, setError] = useState("");

  useEffect(() => {
    const token = params.get("token") ?? "";
    if (!token) {
      setError("Missing sign-in token");
      return;
    }
    if (verifying === token) return;
    verifying = token;
    request("/api/auth/verify", { method: "POST", body: JSON.stringify({ token }) })
      .then(() => {
        navigate("/apps", { replace: true });
        location.reload();
      })
      .catch((err) => setError(message(err)));
  }, [params, navigate]);

  return (
    <Frame title="Sign in">
      <p className="text-sm text-muted-foreground">{error || "Signing in…"}</p>
    </Frame>
  );
}
