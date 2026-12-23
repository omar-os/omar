import type { Metadata, Viewport } from "next";
import "./globals.css";
import "./workflow-design.css";

export const metadata: Metadata = {
  title: "OMAR Mission Control",
  description: "Build and observe principled OMAR workflows.",
  // Same mark as the navbar.
  icons: { icon: "/omar-logo.png", apple: "/omar-logo.png" },
};

export const viewport: Viewport = {
  // Draw under notches (the shell pads by the safe-area insets), and shrink
  // the layout for the on-screen keyboard so the composer stays above it.
  // Carried in `width` because vinext drops `viewportFit` and
  // `interactiveWidget`; keep in step with spa/index.html.
  width: "device-width, viewport-fit=cover, interactive-widget=resizes-content",
  initialScale: 1,
  themeColor: "#08080a",
};

export default function RootLayout({
  children,
}: Readonly<{
  children: React.ReactNode;
}>) {
  return (
    // The theme attribute and the language are set on the client before
    // paint, so the server markup is allowed to differ from them.
    <html lang="en" suppressHydrationWarning>
      <head>
        <script
          // Light is opt-in and kept in local storage; set it before the first
          // paint so a light page never flashes dark. The key is THEME_KEY in
          // settings-menu.tsx, spelled out here because this runs before any
          // module does.
          dangerouslySetInnerHTML={{
            __html:
              'try{if(localStorage.getItem("omar.theme")==="light")document.documentElement.dataset.theme="light"}catch(e){}' +
              // The language: LANGUAGE_KEY and resolveLanguage in lib/i18n.ts.
              'try{var l=null;try{l=localStorage.getItem("omar.language")}catch(e){}if(l!=="en"&&l!=="zh")l=/^zh/i.test(navigator.language||"")?"zh":"en";document.documentElement.lang=l==="zh"?"zh-CN":"en"}catch(e){}',
          }}
        />
      </head>
      <body>{children}</body>
    </html>
  );
}
