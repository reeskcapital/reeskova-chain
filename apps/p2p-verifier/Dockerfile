FROM node:22-alpine
WORKDIR /app
COPY src ./src
COPY public ./public
RUN mkdir /data && chown node:node /data && chmod 700 /data
USER node
ENV P2P_DATA_DIR=/data NODE_ENV=production
EXPOSE 8787
CMD ["node", "src/main.mjs"]
