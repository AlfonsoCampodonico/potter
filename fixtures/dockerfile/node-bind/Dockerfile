# npm ci reads the manifests through bind mounts and caches downloads (with no V8 compile cache, whose
# bytes differ from build to build); the context is copied after.
FROM node:22-alpine@sha256:4e5e4d771c83a7427bf92fa7706b43a3bb0e0374ff2583319a4af2e46e05e694
WORKDIR /app
RUN --mount=type=bind,source=package.json,target=package.json --mount=type=bind,source=package-lock.json,target=package-lock.json --mount=type=cache,target=/root/.npm NODE_DISABLE_COMPILE_CACHE=1 npm ci --no-audit --no-fund
COPY . .
USER node
CMD ["node", "index.js"]
