// Interactive desktop acceptance test for the macOS SMU Lua capture path.
// See macos_capture.md for setup. This is not a headless/unit test.
// External trigger events are CGEvent posts, not hardware HID events.
#import <Cocoa/Cocoa.h>
#import <ApplicationServices/ApplicationServices.h>
#include <unistd.h>
static const int64_t tag = 0x534D554D41434F53LL;
static FILE *logfile;
static int taggedDown, taggedUp, rawDown, rawUp;
static bool failed = false;
static void record(NSString *line) {
    fprintf(logfile, "%s\n", line.UTF8String); fflush(logfile);
}
@interface Sink : NSView
@end
@implementation Sink
- (BOOL)acceptsFirstResponder {return YES;}
- (void)recordKey:(NSEvent*)event down:(BOOL)down {
    if (event.keyCode != 14) return;
    CGEventRef cg = event.CGEvent;
    BOOL ours = cg && CGEventGetIntegerValueField(cg,kCGEventSourceUserData)==tag;
    if (ours) { if (down) taggedDown++; else taggedUp++; }
    else { if (down) rawDown++; else rawUp++; }
    record([NSString stringWithFormat:@"%@ %@ %.6f",ours?@"SMU":@"external",down?@"down":@"up",event.timestamp]);
}
- (void)keyDown:(NSEvent*)event {[self recordKey:event down:YES];}
- (void)keyUp:(NSEvent*)event {[self recordKey:event down:NO];}
@end
static void pump(double seconds) {
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:seconds];
    while (until.timeIntervalSinceNow>0) {
      @autoreleasepool {
        NSEvent *event=[NSApp nextEventMatchingMask:NSEventMaskAny untilDate:until inMode:NSDefaultRunLoopMode dequeue:YES];
        if(event) [NSApp sendEvent:event];
      }
    }
}
static void post(CGKeyCode code, bool down) {
    if (!NSApp.isActive && down) {
        record(@"FAIL: test target not frontmost");
        exit(3);
    }
    CGEventRef event=CGEventCreateKeyboardEvent(NULL,code,down);
    if(!event) exit(4);
    CGEventSetFlags(event,0);
    CGEventPost(kCGHIDEventTap,event);CFRelease(event);
    if (!NSApp.isActive) {
        record(@"FAIL: focus lost during test");
        exit(3);
    }
}
static void key(CGKeyCode code,double secs) {post(code,true);pump(secs);post(code,false);pump(.15);}
static void reset(void){taggedDown=taggedUp=rawDown=rawUp=0;}
static void expect(bool ok,NSString *msg){record([NSString stringWithFormat:@"%@: %@",ok?@"PASS":@"FAIL",msg]);failed|=!ok;}
int main() {
 @autoreleasepool {
  logfile=stdout;
  [NSApplication sharedApplication];[NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
  if(!AXIsProcessTrusted()) {
    record(@"Awaiting Accessibility for SMU Input Test Driver");
    AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)@{(__bridge NSString*)kAXTrustedCheckOptionPrompt:@YES});
    // No input injection before explicit permission.
    for(int i=0;i<120&&!AXIsProcessTrusted();i++)pump(.5);
  }
  if(!AXIsProcessTrusted()){record(@"FAIL: permission not granted");return 2;}
  NSWindow *window=[[NSWindow alloc]initWithContentRect:NSMakeRect(100,100,580,220) styleMask:NSWindowStyleMaskTitled|NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
  window.title=@"SMU input validation — isolated event receiver";
  Sink *sink=[[Sink alloc]initWithFrame:window.contentView.bounds];
  window.contentView=sink;[window makeKeyAndOrderFront:nil];[window makeFirstResponder:sink];[NSApp activateIgnoringOtherApps:YES];pump(.6);
  if(!NSApp.isActive){record(@"FAIL: could not focus receiver");return 3;}
  record(@"Baseline");reset();key(14,.1);
  expect(rawDown==1&&rawUp==1&&taggedDown==0,@"ordinary E delivery");
  record(@"Start F6 script");key(97,.08);pump(.4);
  reset();post(14,true);pump(1.7);post(14,false);pump(.3);
  record([NSString stringWithFormat:@"repeat counts tagged=%d/%d external=%d/%d",taggedDown,taggedUp,rawDown,rawUp]);
  expect(taggedDown>=20&&taggedDown==taggedUp&&rawDown==0&&rawUp==0,@"same-key repeat, no external leakage, balanced output");
  int previous=taggedDown;pump(.3);expect(previous==taggedDown,@"release stops repeat");
  reset();post(14,true);pump(.35);key(97,.06);pump(.2);
  previous=taggedDown;pump(.25);post(14,false);pump(.15);
  record([NSString stringWithFormat:@"cancel counts tagged=%d/%d external=%d/%d",taggedDown,taggedUp,rawDown,rawUp]);
  expect(previous==taggedDown&&taggedDown==taggedUp&&rawDown==0&&rawUp==0,@"F6 cancel while held drains external release");
  reset();key(14,.1);expect(rawDown==1&&rawUp==1&&taggedDown==0,@"ordinary delivery restored");
  record(failed?@"FAILED":@"ALL PASSED");
  [window orderOut:nil];fflush(logfile);return failed?1:0;
 }
}
