/*
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

#import "RCTNativeAnkiCore.h"

#import "anki_core.h"

@implementation RCTNativeAnkiCore {
  // One long-lived collection session, owned by the Rust core. All access is
  // serialized on `_coreQueue` so SQLite/scheduler work never races and never
  // blocks the JS thread.
  void *_session;
  dispatch_queue_t _coreQueue;
}

RCT_EXPORT_MODULE(NativeAnkiCore)

+ (BOOL)requiresMainQueueSetup
{
  return NO;
}

- (instancetype)init
{
  if (self = [super init]) {
    _session = nullptr;
    _coreQueue = dispatch_queue_create("app.forkicards.core", DISPATCH_QUEUE_SERIAL);
  }
  return self;
}

- (void)dealloc
{
  if (_session != nullptr) {
    anki_session_close(_session);
    _session = nullptr;
  }
}

#pragma mark - Helpers

static NSString *AnkiStringFromBuffer(AnkiBuffer buffer)
{
  NSData *data = buffer.data == nullptr
    ? [NSData data]
    : [NSData dataWithBytes:buffer.data length:buffer.len];
  return [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding] ?: @"";
}

// Resolves the on-device collection paths for a profile, creating the profile
// directory if needed, and returns the JSON request expected by the Rust core.
// The collection lives under Application Support so iOS excludes it from
// user-visible storage while keeping it backed up.
static NSString *AnkiOpenRequestForProfile(NSString *profileId, NSString *timeZone, NSError **error)
{
  NSFileManager *fm = [NSFileManager defaultManager];
  NSURL *support = [fm URLForDirectory:NSApplicationSupportDirectory
                              inDomain:NSUserDomainMask
                     appropriateForURL:nil
                                create:YES
                                 error:error];
  if (support == nil) {
    return nil;
  }

  NSURL *profileDir = [[support URLByAppendingPathComponent:@"forkicards" isDirectory:YES]
      URLByAppendingPathComponent:profileId.length > 0 ? profileId : @"default"
                      isDirectory:YES];
  if (![fm createDirectoryAtURL:profileDir
      withIntermediateDirectories:YES
                       attributes:nil
                            error:error]) {
    return nil;
  }

  NSMutableDictionary *request = [@{
    @"collectionPath": [profileDir URLByAppendingPathComponent:@"collection.anki2"].path,
    @"mediaFolderPath": [profileDir URLByAppendingPathComponent:@"collection.media"].path,
    @"mediaDbPath": [profileDir URLByAppendingPathComponent:@"collection.media.db2"].path,
  } mutableCopy];
  // Forwarded so the Rust core can set `TZ` before touching rslib's
  // scheduler: chrono's OS timezone detection isn't reliably correct inside
  // an embedded mobile Rust runtime, which can otherwise make the app compute
  // a different "today" (and due-card order) than Anki Desktop/AnkiMobile.
  if (timeZone.length > 0) {
    request[@"timeZone"] = timeZone;
  }
  NSData *json = [NSJSONSerialization dataWithJSONObject:request options:0 error:error];
  if (json == nil) {
    return nil;
  }
  return [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
}


#pragma mark - Core identity

- (void)getCoreInfo:(RCTPromiseResolveBlock)resolve
             reject:(RCTPromiseRejectBlock)reject
{
  dispatch_async(_coreQueue, ^{
    AnkiResult result = anki_core_info();
    NSString *payload = AnkiStringFromBuffer(result.payload);
    anki_buffer_free(result.payload);

    if (result.status == 0) {
      resolve(payload);
    } else {
      reject(@"ANKI_CORE_INIT",
             payload.length > 0 ? payload : @"The collection engine returned invalid data.",
             nil);
    }
  });
}

#pragma mark - Collection session

- (void)getActiveProfileId:(RCTPromiseResolveBlock)resolve
                    reject:(RCTPromiseRejectBlock)reject
{
  NSString *profileId = [[NSUserDefaults standardUserDefaults]
      stringForKey:@"ForkiCardsActiveProfileId"];
  resolve(profileId.length > 0 ? profileId : @"default");
}

- (void)getAccountRegistry:(RCTPromiseResolveBlock)resolve
                    reject:(RCTPromiseRejectBlock)reject
{
  NSString *accounts = [[NSUserDefaults standardUserDefaults]
      stringForKey:@"ForkiCardsAccounts"];
  resolve(accounts.length > 0 ? accounts : @"[]");
}

- (void)setAccountRegistry:(NSString *)accounts
                   resolve:(RCTPromiseResolveBlock)resolve
                    reject:(RCTPromiseRejectBlock)reject
{
  [[NSUserDefaults standardUserDefaults]
      setObject:(accounts.length > 0 ? accounts : @"[]")
         forKey:@"ForkiCardsAccounts"];
  resolve(nil);
}

- (void)openCollection:(NSString *)request
               resolve:(RCTPromiseResolveBlock)resolve
                reject:(RCTPromiseRejectBlock)reject
{
  dispatch_async(_coreQueue, ^{
    if (self->_session != nullptr) {
      anki_session_close(self->_session);
      self->_session = nullptr;
    }

    // The JS layer passes {profileId, timeZone}; the native layer owns the
    // filesystem layout and turns it into concrete collection paths.
    NSError *parseError = nil;
    NSData *requestData = [request dataUsingEncoding:NSUTF8StringEncoding] ?: [NSData data];
    NSDictionary *requestJson =
        [NSJSONSerialization JSONObjectWithData:requestData options:0 error:&parseError];
    NSString *profileId = [requestJson isKindOfClass:[NSDictionary class]]
        ? (requestJson[@"profileId"] ?: @"default")
        : @"default";
    NSString *timeZone = [requestJson isKindOfClass:[NSDictionary class]]
        ? requestJson[@"timeZone"]
        : nil;

    NSError *pathError = nil;
    NSString *openRequest = AnkiOpenRequestForProfile(profileId, timeZone, &pathError);
    if (openRequest == nil) {
      reject(@"FORKI_OPEN",
             pathError.localizedDescription ?: @"Unable to resolve the collection path.",
             pathError);
      return;
    }

    NSData *input = [openRequest dataUsingEncoding:NSUTF8StringEncoding] ?: [NSData data];
    AnkiSessionResult result =
        anki_session_open((const uint8_t *)input.bytes, input.length);


    if (result.status == 0 && result.handle != nullptr) {
      self->_session = result.handle;
      anki_buffer_free(result.error);
      [[NSUserDefaults standardUserDefaults]
          setObject:(profileId.length > 0 ? profileId : @"default")
             forKey:@"ForkiCardsActiveProfileId"];
      resolve(@"{\"opened\":true}");
    } else {
      NSString *message = AnkiStringFromBuffer(result.error);
      anki_buffer_free(result.error);
      reject(@"FORKI_OPEN", message.length > 0 ? message : @"Unable to open collection.", nil);
    }
  });
}

- (void)closeCollection:(RCTPromiseResolveBlock)resolve
                 reject:(RCTPromiseRejectBlock)reject
{
  dispatch_async(_coreQueue, ^{
    if (self->_session != nullptr) {
      anki_session_close(self->_session);
      self->_session = nullptr;
    }
    resolve(nil);
  });
}

- (void)runCollectionOp:(NSString *)op
                request:(NSString *)request
                resolve:(RCTPromiseResolveBlock)resolve
                 reject:(RCTPromiseRejectBlock)reject
{
  dispatch_async(_coreQueue, ^{
    if (self->_session == nullptr) {
      reject(@"FORKI_NO_SESSION", @"No collection is open.", nil);
      return;
    }

    NSData *input = [request dataUsingEncoding:NSUTF8StringEncoding] ?: [NSData data];
    AnkiResult result = anki_session_run(
        self->_session,
        op.UTF8String,
        (const uint8_t *)input.bytes,
        input.length);

    NSString *payload = AnkiStringFromBuffer(result.payload);
    anki_buffer_free(result.payload);

    if (result.status == 0) {
      resolve(payload);
    } else {
      reject(@"FORKI_OP", payload.length > 0 ? payload : @"Collection operation failed.", nil);
    }
  });
}

- (std::shared_ptr<facebook::react::TurboModule>)getTurboModule:
    (const facebook::react::ObjCTurboModule::InitParams &)params
{
  return std::make_shared<facebook::react::NativeAnkiCoreSpecJSI>(params);
}

@end
