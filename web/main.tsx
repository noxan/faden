import { createRoot } from "react-dom/client";
import { App } from "./App";

// Reuse the root across hot updates so React keeps component state.
const root = (import.meta.hot.data.root ??= createRoot(document.getElementById("root")!));
root.render(<App />);
