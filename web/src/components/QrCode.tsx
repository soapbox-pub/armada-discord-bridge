import QRCode from "qrcode";
import { useEffect, useState } from "react";

import { cn } from "@/lib/utils";

/**
 * Armada's dark-theme QR (armada/src/lib/qrColors.ts): the primary over the
 * page background, 5.5:1, which scanners read as they read armada's login QR.
 */
const MODULES = "#f5479e";
const BACKGROUND = "#15121c";

/** A QR code as an `<img>` of an SVG data URL, never a canvas: fingerprint blockers poison canvas readback. */
export function QrCode({ value, alt, className }: { value: string; alt: string; className?: string }) {
  // Keyed by value so a replaced code (a new login secret) never shows the old one.
  const [rendered, setRendered] = useState<{ value: string; url: string } | null>(null);

  useEffect(() => {
    if (!value) return;
    let active = true;
    QRCode.toString(value, { type: "svg", width: 400, margin: 2, color: { dark: MODULES, light: BACKGROUND }, errorCorrectionLevel: "M" })
      .then((svg) => {
        if (active) setRendered({ value, url: `data:image/svg+xml;utf8,${encodeURIComponent(svg)}` });
      })
      .catch(() => {
        if (active) setRendered(null);
      });
    return () => {
      active = false;
    };
  }, [value]);

  const url = rendered?.value === value ? rendered.url : "";
  if (!url) return <div className={cn("mx-auto aspect-square w-64 animate-pulse clip-corner-lg bg-muted", className)} />;
  return <img src={url} alt={alt} className={cn("mx-auto aspect-square w-64 clip-corner-lg", className)} decoding="async" />;
}
