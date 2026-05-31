/** @type {import('next').NextConfig} */
module.exports = {
  // The SDK ships a native N-API addon, and it dynamic-imports dhi (an ESM
  // package with a .wasm payload) for request validation. Keep both external so
  // the bundler doesn't try to pack the .node binary or the .wasm.
  serverExternalPackages: ["@codegraff/sdk", "dhi"],
};
