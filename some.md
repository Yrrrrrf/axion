This release overhauls the console output for database schema introspection within `axion-db`, delivering a massive upgrade to developer experience (DX) and aligning its visual presentation with the `prism-py` ecosystem.

### 💡 Motivation

The previous `display_summary` and `display_enums` methods provided raw, unformatted text output, which was difficult to parse and visually unappealing. To create a more professional and user-friendly tool, these methods have been completely refactored to produce rich, colorized, and well-structured information directly in the console.

### 🔧 Improvements

*   **Rich Summary Table:** The `display_summary()` method in [axion-db/src/manager.rs](https://github.com/Yrrrrrf/axion/blob/main/axion-core/axion-db/src/manager.rs) no longer uses a basic `Debug` print. It now generates a beautiful, color-coded table that provides a high-level statistical overview of all discovered schemas.
    *   Uses the new [comfy-table](https://crates.io/crates/comfy-table) dependency (added in [axion-core/axion-db/Cargo.toml](https://github.com/Yrrrrrf/axion/blob/main/axion-core/axion-db/Cargo.toml)) for table rendering.
    *   Columns for Tables, Views, Enums, Functions, Procedures, and Triggers are color-coded and right-aligned for readability.
    *   Custom table borders have been configured to match the target UI, with lines only surrounding the header and the final `TOTAL` row.

*   **Enhanced Enum Formatting:** The `display_enums()` method in [axion-db/src/manager.rs](https://github.com/Yrrrrrf/axion/blob/main/axion-core/axion-db/src/manager.rs) has been updated to provide a cleaner and more descriptive output.
    *   Each enum's name is now highlighted in color.
    *   The list of possible values is displayed below the name in a dimmed, italic style, clearly separating the type from its members.

### ✨ Benefits & Impact

*   **Superior Developer Experience (DX):** The new output is significantly easier to read and understand, allowing developers to quickly assess their database structure.
*   **Professional Polish:** The console output now looks polished and professional, improving the overall feel of the library.
*   **Ecosystem Cohesion:** The visual style now closely matches the output from `prism-py`, creating a consistent user experience for developers working with both tools.

### 📖 Developer Notes

*   There are **no breaking changes** to the public API.
*   Developers can now call `model_manager.display_summary()` and `model_manager.display_enums()` to get the new, beautifully formatted console output.
*   The `comfy-table` crate is a new dependency for the `axion-db` crate.

### References

*   This work brings `axion`'s DX closer to the standards set by the [yrrrrrrf/prism-py](https://github.com/Yrrrrrf/prism-py) project.
