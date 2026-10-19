export interface ClientConfig {
  client_protocol?: "openai" | "openai-responses" | "anthropic" | "gemini" | "gemini-interactions";
  upstream_protocol?: "openai" | "openai-responses" | "anthropic" | "gemini" | "gemini-interactions";
  client_path?: string; upstream_url: string; upstream_model?: string;
  stream?: boolean; request_id?: string; created_at?: number; allow_http?: boolean;
  limits?: Partial<{max_request_bytes:number;max_response_bytes:number;max_event_bytes:number;
    max_chunk_bytes:number;max_output_batch_bytes:number;max_stream_bytes:number}>;
  pricing?: {currency:string;input_per_million:string;output_per_million:string;
    cached_input_per_million?:string;cache_creation_per_million?:string};
}
export interface BillingSnapshot {
 request_id:string;upstream_protocol:string;state:"created"|"prepared"|"receiving"|"completed"|"failed"|"cancelled";
 usage:{input_tokens:string|null;output_tokens:string|null;cached_input_tokens:string|null;
 cache_creation_input_tokens:string|null;total_tokens:string|null;estimated_amount:string|null;currency:string|null};
 usage_observed:boolean;stream_terminated:boolean;authoritative:false;revision:string;
}
export interface WasmClientSession {
 prepare_request(input:Uint8Array):string;start_response(status:number,contentType:string):string;
 push_response(input:Uint8Array):Uint8Array;finish():Uint8Array;cancel():string;billing():string;
 is_complete():boolean;fail_response():string;free():void;
}
export interface Route {config:ClientConfig;headers?:HeadersInit|((plan:any,request:Request)=>HeadersInit|Promise<HeadersInit>);credentials?:RequestCredentials}
export interface AdapterOptions {ClientSession:new(configJSON:string)=>WasmClientSession;
 resolve:(request:Request)=>Route|null|Promise<Route|null>;
 onBilling?:(snapshot:BillingSnapshot)=>void;onObserverError?:(error:unknown)=>void;}
export function clientOptions(options:ClientConfig):ClientConfig;
export function createSession(ClientSession:AdapterOptions["ClientSession"],options:ClientConfig,
 observers?:Pick<AdapterOptions,"onBilling"|"onObserverError">):{
 options:ClientConfig;prepare(bytes:Uint8Array):any;begin(status:number,contentType:string):any;
 push(bytes:Uint8Array):Uint8Array;finish():Uint8Array;readonly done:boolean;
 billing():BillingSnapshot;cancel():void;fail():void;close():void};
export function createFetch(options:AdapterOptions&{fetch?:typeof fetch}):typeof fetch;
export interface ClientXHR extends EventTarget {
 readonly UNSENT:0;readonly OPENED:1;readonly HEADERS_RECEIVED:2;readonly LOADING:3;readonly DONE:4;
 readonly readyState:number;readonly status:number;readonly statusText:string;readonly responseURL:string;
 readonly responseText:string;readonly response:any;timeout:number;withCredentials:boolean;
 responseType:""|"text"|"json"|"arraybuffer";
 open(method:string,url:string,async?:boolean):void;setRequestHeader(name:string,value:string):void;
 getResponseHeader(name:string):string|null;getAllResponseHeaders():string;send(body?:BodyInit|null):void;abort():void;
 onreadystatechange:((event:Event)=>void)|null;onprogress:((event:Event)=>void)|null;
 onloadstart:((event:Event)=>void)|null;
 onload:((event:Event)=>void)|null;onerror:((event:Event)=>void)|null;onabort:((event:Event)=>void)|null;
 ontimeout:((event:Event)=>void)|null;onloadend:((event:Event)=>void)|null;
}
export function createXMLHttpRequest(options:AdapterOptions&{XMLHttpRequest?:typeof XMLHttpRequest;maxResponseTextBytes?:number}):{new():ClientXHR};
export class BillingLedger {constructor(options?:{maxRecords?:number});maxRecords:number;
 record(snapshot:BillingSnapshot):boolean;get(requestId:string):BillingSnapshot|undefined;
 snapshots():BillingSnapshot[];clear():void;}
