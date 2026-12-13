use super::{
    Authentication, Client, DeserializeOwned, ExchangeClient, RestClient, Serialize,
    TransportResult, TypedResponse, async_trait,
};

#[async_trait]
impl<A: Authentication + 'static> ExchangeClient for RestClient<A> {
    type Auth = A;

    fn http(&self) -> &Client {
        &self.client
    }

    fn auth(&self) -> &Self::Auth {
        &self.auth
    }

    fn base_url(&self) -> &str {
        &self.config.base_url
    }

    async fn get<T: DeserializeOwned + Send>(
        &self,
        path: &str,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::GET, path, None::<&()>, None::<&()>)
            .await
    }

    async fn get_with_query<Q: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        query: &Q,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::GET, path, Some(query), None::<&()>)
            .await
    }

    async fn request<Q, B, T>(
        &self,
        method: http::Method,
        path: &str,
        query: Option<&Q>,
        body: Option<&B>,
    ) -> TransportResult<TypedResponse<T>>
    where
        Q: Serialize + Send + Sync,
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send,
    {
        Self::request(self, method, path, query, body).await
    }

    async fn post<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::POST, path, None::<&()>, Some(body))
            .await
    }

    async fn put<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::PUT, path, None::<&()>, Some(body))
            .await
    }

    async fn patch<B: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &B,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::PATCH, path, None::<&()>, Some(body))
            .await
    }

    async fn delete<T: DeserializeOwned + Send>(
        &self,
        path: &str,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::DELETE, path, None::<&()>, None::<&()>)
            .await
    }

    async fn delete_with_query<Q: Serialize + Send + Sync, T: DeserializeOwned + Send>(
        &self,
        path: &str,
        query: &Q,
    ) -> TransportResult<TypedResponse<T>> {
        self.request(http::Method::DELETE, path, Some(query), None::<&()>)
            .await
    }
}
