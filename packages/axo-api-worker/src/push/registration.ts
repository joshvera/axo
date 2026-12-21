import { z } from "zod";
import {
  DEFAULT_APNS_ENVIRONMENT,
  DEFAULT_APNS_TOPIC,
  apnsDestinationSchemaFor,
  type ApnsScope,
} from "./apns";

const installation = {
  installationId: z.uuid(),
  revision: z.number().int().positive().max(Number.MAX_SAFE_INTEGER),
};

/** A durable device-local revision fences late registration, rotation and sign-out requests. */
export function pushRegistrationSchemaFor(scope: ApnsScope) {
  return z.discriminatedUnion("action", [
    z.strictObject({
      ...installation,
      action: z.literal("enable"),
      previews: z.enum(["generic", "message"]).default("generic"),
      destination: apnsDestinationSchemaFor(scope),
    }),
    z.strictObject({ ...installation, action: z.literal("disable") }),
  ]);
}

export const pushRegistrationSchema = pushRegistrationSchemaFor({
  topic: DEFAULT_APNS_TOPIC,
  environment: DEFAULT_APNS_ENVIRONMENT,
});
export type PushRegistration = z.infer<typeof pushRegistrationSchema>;
export type PushOwner = { accountId: string; sessionDigest: string; expiresAt: number };
export type PushRegistrationResult = "saved" | "stale" | "conflict" | "limited";

/** No token, session digest or destination is returned to the client. */
export type PushRegistrationReceipt = { revision: number };
