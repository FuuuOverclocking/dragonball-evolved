use api::helpers::fd::MergeFd;
use api::helpers::{SerializedReplyError, SerializedReplyWaiter};
use api::metadata::{OPERATIONS, Op};
use api::{ApiError, ApiErrorKind, ApiResult, VmmCommand};
use hyper_uds::{Body, Request, Response, StatusCode, header};
use logger::error;
use vmm::VmmClient;

pub async fn service(vmm_client: VmmClient, req: Request<Body>) -> Response<Body> {
    let vmm_command = match parse(req) {
        Ok(cmd) => cmd,
        Err(resp) => return *resp,
    };

    let (request, waiter) = vmm_command.into_request();
    if let Err(error) = vmm_client.send(request) {
        return operation_error(error.into());
    }

    wait_and_respond(waiter).await
}

async fn wait_and_respond(waiter: SerializedReplyWaiter) -> Response<Body> {
    let reply = match waiter.await {
        Ok(reply) => reply,
        Err(SerializedReplyError::Operation(error)) => return operation_error(error),
        Err(error) => {
            return operation_error(ApiError::new(
                ApiErrorKind::Internal,
                format_args!("wait and make response: {error}"),
            ));
        }
    };

    let result = (|| -> std::io::Result<Body> {
        let mut body = Body::json(&reply.value)?;
        for fd in reply.fds {
            body.fds_mut().push(fd)?;
        }
        Ok(body)
    })();

    match result {
        Ok(body) => json_response(StatusCode::OK, body),
        Err(error) => operation_error(ApiError::new(
            ApiErrorKind::Internal,
            format_args!("wait and make response: {error}"),
        )),
    }
}

fn parse(req: Request<Body>) -> Result<VmmCommand, Box<Response<Body>>> {
    let (parts, body) = req.into_parts();

    // Routes match path.
    let routes = OPERATIONS
        .iter()
        .filter_map(|op| op.route.map(|r| (op, r)))
        .filter(|(_, r)| r.path == parts.uri.path());

    // Routes match path and method.
    let Some((op, _)) = routes
        .clone()
        .find(|(_, route)| route.method == parts.method.as_str())
    else {
        return Err(Box::new(method_not_match(
            routes
                .map(|(_, route)| route.method)
                .collect::<Vec<_>>()
                .join(", "),
        )));
    };

    let cmd = match parse_body(op, body) {
        Ok(cmd) => cmd,
        Err(error) => return Err(Box::new(operation_error(error))),
    };

    Ok(cmd)
}

fn method_not_match(allow_list: String) -> Response<Body> {
    if allow_list.is_empty() {
        return error_response(
            StatusCode::NOT_FOUND,
            ApiError::new(ApiErrorKind::InvalidArgument, "route not found"),
        );
    }

    let mut response = error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        ApiError::new(ApiErrorKind::InvalidArgument, "method not allowed"),
    );
    if let Ok(allow_list) = allow_list.parse() {
        response.headers_mut().insert(header::ALLOW, allow_list);
    }

    response
}

fn json_response(status: StatusCode, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

fn status_of(kind: ApiErrorKind) -> StatusCode {
    match kind {
        ApiErrorKind::InvalidArgument | ApiErrorKind::Unsupported => StatusCode::BAD_REQUEST,
        ApiErrorKind::InvalidState | ApiErrorKind::Busy | ApiErrorKind::Aborted => {
            StatusCode::CONFLICT
        }
        ApiErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        ApiErrorKind::Overloaded | ApiErrorKind::ShuttingDown => StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorKind::ReplyDropped | ApiErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn operation_error(error: ApiError) -> Response<Body> {
    error_response(status_of(error.kind()), error)
}

fn error_response(status: StatusCode, error: ApiError) -> Response<Body> {
    match Body::json(&error) {
        Ok(body) => json_response(status, body),
        Err(encoding_error) => {
            error!(
                "failed to serialize error to json: {encoding_error}, original status: {status}, error: {error}"
            );
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                Body::from(r#"{"error":"failed to serialize error response"}"#),
            )
        }
    }
}

fn parse_body(op: &Op, mut body: Body) -> ApiResult<VmmCommand> {
    let input = if body.is_empty() {
        b"null".as_slice()
    } else {
        body.as_bytes()
    };

    let mut command = (op.parse)(input.into())
        .map_err(|error| ApiError::new(ApiErrorKind::InvalidArgument, error))?;
    let mut fds: Vec<_> = (0..body.fds().len())
        .map(|index| body.fds_mut().take(index))
        .collect();
    command.merge_fd(&mut fds)?;

    if fds.iter().any(Option::is_some) {
        return Err(ApiError::new(
            ApiErrorKind::InvalidArgument,
            "unexpected file descriptors",
        ));
    }

    Ok(command)
}
